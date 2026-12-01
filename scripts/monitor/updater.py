"""Self-contained GitHub version checker and safe in-place updater (stdlib only)."""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
import zipfile
from collections.abc import Callable
from typing import Any

from .config import PLUGIN_ROOT, log_msg

DEFAULT_REPO_SLUG = "LEFTX1/antigravity-conversation-monitor"
DEFAULT_BRANCH = "main"
UPDATE_CACHE_FILENAME = "update_check.json"
CACHE_TTL_SEC = 6 * 3600

MANAGED_TOP_FILES = (
    "plugin.json",
    "README.md",
    "CHANGELOG.md",
    "LICENSE",
    "requirements.txt",
    "pyproject.toml",
    "mcp_config.json",
    "hooks.json",
)
MANAGED_DIRS = ("assets", "scripts", "skills", "ui")
STALE_PRUNE_EXTS = (".py", ".js", ".css", ".html", ".md", ".svg", ".json")

_SEMVER_RE = re.compile(r"^\s*v?(\d+)(?:\.(\d+))?(?:\.(\d+))?(.*)$")
_GITHUB_SLUG_RE = re.compile(r"github\.com[:/]([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+?)(?:\.git|/.*)?$")


def parse_semver(ver: str | None) -> tuple[tuple[int, int, int], int, str]:
    """Parse semantic version strings into comparable tuples (stable > prerelease)."""
    raw = str(ver or "").strip()
    match = _SEMVER_RE.match(raw)
    if not match:
        return ((0, 0, 0), 0, raw)
    major = int(match.group(1) or 0)
    minor = int(match.group(2) or 0)
    patch = int(match.group(3) or 0)
    tail = (match.group(4) or "").strip()
    if tail.startswith("-"):
        return ((major, minor, patch), 0, tail[1:])
    return ((major, minor, patch), 1, tail)


def is_newer_version(remote_ver: str | None, local_ver: str | None) -> bool:
    """Return True when remote_ver is strictly greater than local_ver."""
    if not remote_ver:
        return False
    return parse_semver(remote_ver) > parse_semver(local_ver)


def extract_github_slug(repo_field: Any, homepage: str = "", fallback: str = DEFAULT_REPO_SLUG) -> str:
    """Resolve `owner/repo` slug from plugin manifest metadata."""
    candidates: list[str] = []
    if isinstance(repo_field, dict):
        candidates.append(str(repo_field.get("url") or ""))
    elif isinstance(repo_field, str):
        candidates.append(repo_field)
    if homepage:
        candidates.append(str(homepage))
    for item in candidates:
        match = _GITHUB_SLUG_RE.search(item.strip())
        if match:
            slug = match.group(1).rstrip("/")
            if slug.endswith(".git"):
                slug = slug[:-4]
            return slug
    return fallback


def read_local_manifest(plugin_root: str = PLUGIN_ROOT) -> dict[str, Any]:
    """Read local plugin.json safely with UTF-8 BOM tolerance."""
    path = os.path.join(plugin_root, "plugin.json")
    try:
        with open(path, encoding="utf-8-sig") as fp:
            data = json.load(fp)
        return data if isinstance(data, dict) else {}
    except Exception:
        return {}


def extract_changelog_section(changelog_text: str, target_version: str = "") -> str:
    """Extract release notes for target_version or the top changelog entry."""
    if not changelog_text:
        return ""
    blocks: list[tuple[str, list[str]]] = []
    cur_ver = ""
    cur_lines: list[str] = []
    for line in changelog_text.splitlines():
        match = re.match(r"^##\s+\[?v?([^\]\s]+)\]?", line.strip())
        if match:
            if cur_ver or cur_lines:
                blocks.append((cur_ver, cur_lines))
            cur_ver = match.group(1)
            cur_lines = []
        elif cur_ver:
            cur_lines.append(line)
    if cur_ver or cur_lines:
        blocks.append((cur_ver, cur_lines))

    picked: list[str] = []
    for ver, body in blocks:
        if target_version and ver.lstrip("v") == str(target_version).lstrip("v"):
            picked = body
            break
    if not picked and blocks:
        picked = blocks[0][1]
    cleaned = [ln.rstrip() for ln in picked if ln.strip()]
    return "\n".join(cleaned[:10])[:560].rstrip()


def _default_fetch_text(url: str, timeout_sec: float) -> str:
    req = urllib.request.Request(
        url,
        headers={
            "User-Agent": "Antigravity-Conversation-Monitor-Updater/1.0",
            "Cache-Control": "no-cache",
            "Pragma": "no-cache",
        },
    )
    with urllib.request.urlopen(req, timeout=timeout_sec) as resp:
        return resp.read().decode("utf-8-sig")


def _default_download_file(url: str, dest_path: str, timeout_sec: float) -> None:
    req = urllib.request.Request(
        url,
        headers={"User-Agent": "Antigravity-Conversation-Monitor-Updater/1.0"},
    )
    with urllib.request.urlopen(req, timeout=timeout_sec) as resp, open(dest_path, "wb") as out:
        shutil.copyfileobj(resp, out)


def _commands_for_slug(slug: str, branch: str = DEFAULT_BRANCH) -> dict[str, str]:
    return {
        "windows": f"irm https://raw.githubusercontent.com/{slug}/{branch}/install.ps1 | iex",
        "unix": f"curl -fsSL https://raw.githubusercontent.com/{slug}/{branch}/install.sh | bash",
        "agy": f"agy plugin install https://github.com/{slug}",
    }


def _read_cache(data_dir: str) -> dict[str, Any]:
    path = os.path.join(data_dir, UPDATE_CACHE_FILENAME)
    if os.path.exists(path):
        try:
            with open(path, encoding="utf-8") as fp:
                data = json.load(fp)
            if isinstance(data, dict):
                return data
        except Exception:
            pass
    return {}


def _write_cache(data_dir: str, payload: dict[str, Any]) -> None:
    os.makedirs(data_dir, exist_ok=True)
    path = os.path.join(data_dir, UPDATE_CACHE_FILENAME)
    tmp = f"{path}.{os.getpid()}.tmp"
    try:
        with open(tmp, "w", encoding="utf-8") as fp:
            json.dump(payload, fp, ensure_ascii=False, indent=2)
        os.replace(tmp, path)
    except Exception:
        try:
            if os.path.exists(tmp):
                os.remove(tmp)
        except OSError:
            pass


def check_plugin_update(
    data_dir: str,
    force: bool = False,
    timeout_sec: float = 5.0,
    plugin_root: str = PLUGIN_ROOT,
    fetch_text: Callable[[str, float], str] | None = None,
) -> dict[str, Any]:
    """Check remote plugin.json on GitHub with 6h local disk cache."""
    manifest = read_local_manifest(plugin_root)
    local_ver = str(manifest.get("version") or "0.0.0").strip()
    slug = extract_github_slug(manifest.get("repository"), str(manifest.get("homepage") or ""), DEFAULT_REPO_SLUG)
    repo_url = f"https://github.com/{slug}"
    release_url = f"{repo_url}/releases"
    is_git = os.path.isdir(os.path.join(plugin_root, ".git"))
    cmds = _commands_for_slug(slug)

    cached = _read_cache(data_dir)
    now = time.time()
    pending_ver = str(cached.get("pending_restart_version") or "").strip()
    if pending_ver and not is_newer_version(pending_ver, local_ver):
        pending_ver = ""

    cached_at = float(cached.get("checked_at_ms") or 0) / 1000.0
    if (
        not force
        and cached.get("ok")
        and cached.get("current_version") == local_ver
        and cached_at > 0
        and (now - cached_at) < CACHE_TTL_SEC
    ):
        out = dict(cached)
        out["from_cache"] = True
        out["install_mode"] = "git" if is_git else "zip"
        out["commands"] = cmds
        return out

    if pending_ver and not force:
        return {
            "ok": True,
            "current_version": local_ver,
            "latest_version": pending_ver,
            "has_update": False,
            "restart_required": True,
            "pending_restart_version": pending_ver,
            "checked_at_ms": int(cached.get("checked_at_ms") or int(now * 1000)),
            "repo_url": repo_url,
            "release_url": release_url,
            "release_notes": str(cached.get("release_notes") or ""),
            "install_mode": "git" if is_git else "zip",
            "commands": cmds,
            "from_cache": True,
            "error": "",
        }

    fetcher = fetch_text or _default_fetch_text
    bust = f"?t={int(now // 60)}" if force else ""
    remote_manifest_url = f"https://raw.githubusercontent.com/{slug}/{DEFAULT_BRANCH}/plugin.json{bust}"
    try:
        raw_json = fetcher(remote_manifest_url, timeout_sec)
        remote_manifest = json.loads(raw_json)
        if not isinstance(remote_manifest, dict) or not remote_manifest.get("version"):
            raise ValueError("远端 plugin.json 缺少 version 字段")
        remote_ver = str(remote_manifest["version"]).strip()
        effective_local = pending_ver if (pending_ver and is_newer_version(pending_ver, local_ver)) else local_ver
        has_update = is_newer_version(remote_ver, effective_local)

        notes = str(cached.get("release_notes") or "") if cached.get("latest_version") == remote_ver else ""
        if has_update or (force and not notes):
            try:
                ch_raw = fetcher(
                    f"https://raw.githubusercontent.com/{slug}/{DEFAULT_BRANCH}/CHANGELOG.md{bust}",
                    timeout_sec,
                )
                notes = extract_changelog_section(ch_raw, remote_ver)
            except Exception:
                notes = notes or ""

        res: dict[str, Any] = {
            "ok": True,
            "current_version": local_ver,
            "latest_version": remote_ver,
            "has_update": has_update,
            "restart_required": bool(pending_ver and not has_update),
            "pending_restart_version": pending_ver if not has_update else "",
            "checked_at_ms": int(now * 1000),
            "repo_url": repo_url,
            "release_url": release_url,
            "release_notes": notes,
            "install_mode": "git" if is_git else "zip",
            "commands": cmds,
            "from_cache": False,
            "error": "",
        }
        _write_cache(data_dir, res)
        return res
    except (urllib.error.URLError, TimeoutError, ValueError, json.JSONDecodeError, OSError) as exc:
        err_msg = f"检查更新失败：{exc}"
        log_msg(data_dir, err_msg)
        fallback_latest = str(cached.get("latest_version") or local_ver)
        fallback_has = (
            bool(cached.get("has_update"))
            and cached.get("current_version") == local_ver
            and not pending_ver
        )
        return {
            "ok": False,
            "current_version": local_ver,
            "latest_version": pending_ver or fallback_latest,
            "has_update": fallback_has,
            "restart_required": bool(pending_ver),
            "pending_restart_version": pending_ver,
            "checked_at_ms": int(cached.get("checked_at_ms") or int(now * 1000)),
            "repo_url": repo_url,
            "release_url": release_url,
            "release_notes": str(cached.get("release_notes") or ""),
            "install_mode": "git" if is_git else "zip",
            "commands": cmds,
            "from_cache": False,
            "error": err_msg,
        }


def _safe_extract_zip(zip_path: str, dest_dir: str) -> str:
    """Safely extract GitHub archive preventing path traversal and return root dir."""
    abs_dest = os.path.abspath(dest_dir)
    with zipfile.ZipFile(zip_path, "r") as zf:
        for member in zf.infolist():
            norm = os.path.normpath(member.filename)
            if os.path.isabs(member.filename) or norm.startswith("..") or ".." in norm.split(os.sep):
                raise ValueError(f"不安全的压缩包路径: {member.filename}")
            target = os.path.abspath(os.path.join(abs_dest, norm))
            if not (target == abs_dest or target.startswith(abs_dest + os.sep)):
                raise ValueError(f"压缩包路径越界: {member.filename}")
        zf.extractall(abs_dest)

    for entry in os.listdir(abs_dest):
        sub = os.path.join(abs_dest, entry)
        if os.path.isdir(sub) and os.path.isfile(os.path.join(sub, "plugin.json")):
            return sub
    raise ValueError("更新包缺少 plugin.json")


def _atomic_copy_file(src: str, dst: str) -> None:
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    tmp = f"{dst}.{os.getpid()}.upd.tmp"
    shutil.copy2(src, tmp)
    os.replace(tmp, dst)


def _sync_managed_tree(src_root: str, dst_root: str) -> None:
    """Overwrite managed plugin files/dirs without touching data/ or .git/."""
    for fname in MANAGED_TOP_FILES:
        src_file = os.path.join(src_root, fname)
        if os.path.isfile(src_file):
            _atomic_copy_file(src_file, os.path.join(dst_root, fname))

    for dname in MANAGED_DIRS:
        src_dir = os.path.join(src_root, dname)
        if not os.path.isdir(src_dir):
            continue
        dst_dir = os.path.join(dst_root, dname)
        expected_rel: set[str] = set()
        for cur_root, dirnames, filenames in os.walk(src_dir):
            dirnames[:] = [d for d in dirnames if d not in ("__pycache__", "node_modules", ".pytest_cache")]
            rel_dir = os.path.relpath(cur_root, src_dir)
            for fn in filenames:
                if fn.endswith(".pyc"):
                    continue
                rel_path = fn if rel_dir == "." else os.path.join(rel_dir, fn)
                expected_rel.add(os.path.normpath(rel_path))
                _atomic_copy_file(os.path.join(cur_root, fn), os.path.join(dst_dir, rel_path))

        if os.path.isdir(dst_dir):
            for cur_root, dirnames, filenames in os.walk(dst_dir):
                dirnames[:] = [d for d in dirnames if d not in ("__pycache__", "node_modules", ".pytest_cache")]
                rel_dir = os.path.relpath(cur_root, dst_dir)
                for fn in filenames:
                    if not fn.endswith(STALE_PRUNE_EXTS):
                        continue
                    rel_path = os.path.normpath(fn if rel_dir == "." else os.path.join(rel_dir, fn))
                    if rel_path not in expected_rel:
                        try:
                            os.remove(os.path.join(cur_root, fn))
                        except OSError:
                            pass


def apply_plugin_update(
    data_dir: str,
    timeout_sec: float = 25.0,
    plugin_root: str = PLUGIN_ROOT,
    download_file: Callable[[str, str, float], None] | None = None,
    fetch_text: Callable[[str, float], str] | None = None,
) -> dict[str, Any]:
    """Apply update via git pull (for git clones) or safe zip replacement preserving data/."""
    manifest = read_local_manifest(plugin_root)
    prev_ver = str(manifest.get("version") or "0.0.0").strip()
    slug = extract_github_slug(manifest.get("repository"), str(manifest.get("homepage") or ""), DEFAULT_REPO_SLUG)
    repo_url = f"https://github.com/{slug}"
    cmds = _commands_for_slug(slug)

    if os.path.isdir(os.path.join(plugin_root, ".git")) and shutil.which("git"):
        cflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        st_proc = subprocess.run(
            ["git", "-C", plugin_root, "status", "--porcelain", "--untracked-files=no"],
            capture_output=True,
            text=True,
            timeout=10,
            creationflags=cflags,
        )
        if st_proc.returncode == 0 and st_proc.stdout.strip():
            return {
                "ok": False,
                "needs_manual": True,
                "current_version": prev_ver,
                "repo_url": repo_url,
                "commands": cmds,
                "error": "检测到本地 Git 仓库存在未提交改动，请先提交或使用 git pull 手动同步。",
            }
        pull_proc = subprocess.run(
            ["git", "-C", plugin_root, "pull", "--ff-only", "origin", DEFAULT_BRANCH],
            capture_output=True,
            text=True,
            timeout=timeout_sec,
            creationflags=cflags,
        )
        if pull_proc.returncode != 0:
            err = (pull_proc.stderr or pull_proc.stdout or "git pull 失败").strip()
            return {
                "ok": False,
                "needs_manual": True,
                "current_version": prev_ver,
                "repo_url": repo_url,
                "commands": cmds,
                "error": f"Git 拉取更新失败：{err}",
            }
    else:
        tmp_dir = tempfile.mkdtemp(prefix="cm_upd_")
        try:
            zip_url = f"{repo_url}/archive/refs/heads/{DEFAULT_BRANCH}.zip"
            zip_path = os.path.join(tmp_dir, "plugin.zip")
            downloader = download_file or _default_download_file
            downloader(zip_url, zip_path, timeout_sec)
            extracted = _safe_extract_zip(zip_path, os.path.join(tmp_dir, "src"))
            _sync_managed_tree(extracted, plugin_root)
        except Exception as exc:
            err_msg = f"写入更新失败：{exc}"
            log_msg(data_dir, err_msg)
            return {
                "ok": False,
                "needs_manual": True,
                "current_version": prev_ver,
                "repo_url": repo_url,
                "commands": cmds,
                "error": err_msg,
            }
        finally:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    new_manifest = read_local_manifest(plugin_root)
    new_ver = str(new_manifest.get("version") or prev_ver).strip()
    notes = ""
    local_changelog = os.path.join(plugin_root, "CHANGELOG.md")
    if os.path.isfile(local_changelog):
        try:
            with open(local_changelog, encoding="utf-8") as cf:
                notes = extract_changelog_section(cf.read(), new_ver)
        except OSError:
            pass
    elif fetch_text:
        try:
            notes = extract_changelog_section(
                fetch_text(f"https://raw.githubusercontent.com/{slug}/{DEFAULT_BRANCH}/CHANGELOG.md", 5.0),
                new_ver,
            )
        except Exception:
            pass

    now_ms = int(time.time() * 1000)
    _write_cache(
        data_dir,
        {
            "ok": True,
            "current_version": new_ver,
            "latest_version": new_ver,
            "has_update": False,
            "restart_required": True,
            "pending_restart_version": new_ver,
            "checked_at_ms": now_ms,
            "repo_url": repo_url,
            "release_url": f"{repo_url}/releases",
            "release_notes": notes,
            "install_mode": "git" if os.path.isdir(os.path.join(plugin_root, ".git")) else "zip",
            "commands": cmds,
            "error": "",
        },
    )
    return {
        "ok": True,
        "previous_version": prev_ver,
        "updated_version": new_ver,
        "current_version": new_ver,
        "latest_version": new_ver,
        "has_update": False,
        "restart_required": True,
        "pending_restart_version": new_ver,
        "repo_url": repo_url,
        "release_url": f"{repo_url}/releases",
        "release_notes": notes,
        "commands": cmds,
        "message": f"已更新至 v{new_ver}（本地配置与状态已保留），请在 Customizations 中重载插件或重启客户端生效。",
        "error": "",
    }
