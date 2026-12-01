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
MCP_SERVER_NAME = "conversation-monitor_status"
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


BOOT_VERSION = str(read_local_manifest(PLUGIN_ROOT).get("version") or "").strip()


def _pid_alive(pid: Any) -> bool:
    try:
        pid_int = int(pid)
        if pid_int <= 0:
            return False
    except (TypeError, ValueError):
        return False

    if os.name == "nt":
        try:
            import ctypes

            k32 = ctypes.windll.kernel32
            handle = k32.OpenProcess(0x1000, False, pid_int)
            if not handle:
                return ctypes.GetLastError() == 5
            code = ctypes.c_ulong()
            ok = k32.GetExitCodeProcess(handle, ctypes.byref(code))
            k32.CloseHandle(handle)
            return bool(ok and code.value == 259)
        except Exception:
            return True

    try:
        os.kill(pid_int, 0)
        return True
    except OSError:
        return False


def _discover_ls_endpoint(data_dir: str | None = None) -> tuple[str | None, str | None]:
    """Locate a reachable Antigravity Language Server (addr, csrf) without external deps."""
    candidates: list[tuple[str, str]] = []
    env_addr = str(os.environ.get("ANTIGRAVITY_LS_ADDRESS") or "").strip().replace("localhost:", "127.0.0.1:")
    env_csrf = str(os.environ.get("ANTIGRAVITY_CSRF_TOKEN") or "").strip()
    if env_addr and env_csrf:
        candidates.append((env_addr, env_csrf))

    if data_dir:
        hint_path = os.path.join(data_dir, "ls_endpoint.json")
        if os.path.isfile(hint_path):
            try:
                with open(hint_path, encoding="utf-8") as fp:
                    hint = json.load(fp)
                h_addr = str(hint.get("addr") or "").strip().replace("localhost:", "127.0.0.1:")
                h_csrf = str(hint.get("csrf") or "").strip()
                if h_addr and h_csrf:
                    candidates.append((h_addr, h_csrf))
            except Exception:
                pass

    home = os.path.expanduser("~")
    daemon_files: list[tuple[float, str]] = []
    for sub in ("antigravity", "antigravity-ide"):
        ddir = os.path.join(home, ".gemini", sub, "daemon")
        if not os.path.isdir(ddir):
            continue
        try:
            for name in os.listdir(ddir):
                if name.endswith(".json"):
                    fp = os.path.join(ddir, name)
                    try:
                        daemon_files.append((os.path.getmtime(fp), fp))
                    except OSError:
                        pass
        except OSError:
            pass

    daemon_files.sort(reverse=True)
    for _, fp in daemon_files[:12]:
        try:
            with open(fp, encoding="utf-8") as f:
                info = json.load(f)
            port, csrf = info.get("httpPort"), info.get("csrfToken")
            if port and csrf and _pid_alive(info.get("pid")):
                candidates.append((f"127.0.0.1:{port}", str(csrf)))
        except Exception:
            continue

    seen: set[tuple[str, str]] = set()
    for addr, csrf in candidates:
        if (addr, csrf) in seen:
            continue
        seen.add((addr, csrf))
        try:
            req = urllib.request.Request(f"http://{addr}/healthz", method="GET")
            with urllib.request.urlopen(req, timeout=0.6) as resp:
                if resp.status == 200:
                    return addr, csrf
        except Exception:
            continue
    return None, None


def schedule_mcp_server_refresh(
    server_name: str = MCP_SERVER_NAME,
    data_dir: str | None = None,
    delay_sec: float = 0.6,
) -> bool:
    """Spawn a detached helper that asks Antigravity LS to restart this MCP server after RPC reply."""
    addr, csrf = _discover_ls_endpoint(data_dir)
    if not addr or not csrf:
        return False

    script = (
        "import json,sys,time,urllib.request;"
        "time.sleep(max(0.1,float(sys.argv[1])));"
        "req=urllib.request.Request("
        "f'http://{sys.argv[2]}/exa.language_server_pb.LanguageServerService/RefreshMcpServers',"
        "data=json.dumps({'serverName':sys.argv[4]}).encode('utf-8'),"
        "headers={'Content-Type':'application/json','x-codeium-csrf-token':sys.argv[3]});"
        "urllib.request.urlopen(req,timeout=5).read()"
    )
    try:
        import sys

        subprocess.Popen(
            [sys.executable, "-c", script, f"{delay_sec:.2f}", addr, csrf, server_name],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            close_fds=True,
            start_new_session=(os.name != "nt"),
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        return True
    except Exception:
        return False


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

    trimmed: list[str] = []
    prev_blank = True
    for raw in picked:
        ln = raw.rstrip()
        if not ln.strip():
            if not prev_blank:
                trimmed.append("")
            prev_blank = True
        else:
            trimmed.append(ln)
            prev_blank = False
    while trimmed and not trimmed[-1]:
        trimmed.pop()

    max_lines = 40
    max_chars = 2400
    out_lines: list[str] = []
    total_chars = 0
    truncated = False
    for ln in trimmed:
        if len(out_lines) >= max_lines:
            truncated = True
            break
        add_len = len(ln) + (1 if out_lines else 0)
        if total_chars + add_len > max_chars:
            if not out_lines:
                out_lines.append(ln[: max_chars - 1].rstrip() + "…")
            truncated = True
            break
        out_lines.append(ln)
        total_chars += add_len

    if truncated and out_lines and not out_lines[-1].endswith("…"):
        out_lines.append("- …")
    return "\n".join(out_lines).rstrip()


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
    boot_version: str | None = None,
) -> dict[str, Any]:
    """Check remote plugin.json on GitHub with 6h local disk cache."""
    manifest = read_local_manifest(plugin_root)
    local_ver = str(manifest.get("version") or "0.0.0").strip()
    effective_boot = (
        boot_version
        if boot_version is not None
        else (BOOT_VERSION if os.path.abspath(plugin_root) == os.path.abspath(PLUGIN_ROOT) else None)
    )
    slug = extract_github_slug(manifest.get("repository"), str(manifest.get("homepage") or ""), DEFAULT_REPO_SLUG)
    repo_url = f"https://github.com/{slug}"
    release_url = f"{repo_url}/releases"
    is_git = os.path.isdir(os.path.join(plugin_root, ".git"))
    cmds = _commands_for_slug(slug)

    cached = _read_cache(data_dir)
    now = time.time()
    cur_pid = os.getpid()
    applied_pid = int(cached.get("applied_by_pid") or 0)
    pending_ver = str(cached.get("pending_restart_version") or "").strip()
    if pending_ver:
        if applied_pid and applied_pid != cur_pid:
            pending_ver = ""
        elif not applied_pid and not is_newer_version(pending_ver, local_ver):
            pending_ver = ""
    if effective_boot and local_ver and effective_boot != local_ver:
        pending_ver = local_ver

    cached_at = float(cached.get("checked_at_ms") or 0) / 1000.0
    if (
        not force
        and cached.get("ok")
        and cached.get("current_version") == local_ver
        and cached_at > 0
        and (now - cached_at) < CACHE_TTL_SEC
        and (not cached.get("release_notes") or cached.get("changelog_v") == 2)
        and not (effective_boot and effective_boot != local_ver)
    ):
        out = dict(cached)
        out["from_cache"] = True
        out["install_mode"] = "git" if is_git else "zip"
        out["commands"] = cmds
        if not pending_ver and out.get("restart_required"):
            out["restart_required"] = False
            out["pending_restart_version"] = ""
            out.pop("applied_by_pid", None)
            _write_cache(data_dir, out)
        return out

    if pending_ver and not force:
        return {
            "ok": True,
            "current_version": effective_boot or local_ver,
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
        if has_update or force or not notes or cached.get("changelog_v") != 2:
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
            "applied_by_pid": cur_pid if (pending_ver and not has_update and applied_pid == cur_pid) else 0,
            "checked_at_ms": int(now * 1000),
            "repo_url": repo_url,
            "release_url": release_url,
            "release_notes": notes,
            "changelog_v": 2,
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
    auto_refresh: bool = True,
    refresh_fn: Callable[[str, str | None], bool] | None = None,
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
    cur_pid = os.getpid()
    auto_reloaded = False
    if auto_refresh:
        if refresh_fn is not None:
            auto_reloaded = bool(refresh_fn(MCP_SERVER_NAME, data_dir))
        elif download_file is None and os.path.abspath(plugin_root) == os.path.abspath(PLUGIN_ROOT):
            auto_reloaded = schedule_mcp_server_refresh(MCP_SERVER_NAME, data_dir=data_dir)

    _write_cache(
        data_dir,
        {
            "ok": True,
            "current_version": new_ver,
            "latest_version": new_ver,
            "has_update": False,
            "restart_required": True,
            "pending_restart_version": new_ver,
            "applied_by_pid": cur_pid,
            "checked_at_ms": now_ms,
            "repo_url": repo_url,
            "release_url": f"{repo_url}/releases",
            "release_notes": notes,
            "changelog_v": 2,
            "install_mode": "git" if os.path.isdir(os.path.join(plugin_root, ".git")) else "zip",
            "commands": cmds,
            "error": "",
        },
    )
    msg = (
        f"已更新至 v{new_ver}（本地配置与状态已保留），已自动触发后台 MCP 服务重载；请关闭并重开本面板使用新版。"
        if auto_reloaded
        else f"已更新至 v{new_ver}（本地配置与状态已保留），请在 Customizations 中重载插件或重启客户端生效。"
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
        "auto_reloaded": auto_reloaded,
        "repo_url": repo_url,
        "release_url": f"{repo_url}/releases",
        "release_notes": notes,
        "commands": cmds,
        "message": msg,
        "error": "",
    }
