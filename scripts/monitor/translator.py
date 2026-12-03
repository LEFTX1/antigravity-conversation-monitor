"""Automatic English-to-Chinese conversation title translator and cache manager (stdlib only)."""

from __future__ import annotations

import json
import os
import re
import time
import urllib.parse
import urllib.request
from collections.abc import Callable, Sequence

from .classifier import strip_status_badges
from .config import log_msg

TRANSLATION_CACHE_FILENAME = "translations_cache.json"
LEGACY_CACHE_PATH = os.path.join(
    os.path.expanduser("~"),
    ".gemini",
    "config",
    "plugins",
    "auto-translate-conversations",
    "translations_cache.json",
)
FAILED_BACKOFF_SEC = 120.0

TERM_REPLACEMENTS: tuple[tuple[str, str], ...] = (
    (r"反重力", "Antigravity"),
    (r"驱动器\s*([A-Za-z])", r"\1 盘"),
    (r"([A-Za-z])\s*盘", r"\1 盘"),
    (r"吃到饱", "自助"),
    (r"音讯", "音频"),
    (r"视讯", "视频"),
    (r"文稿提取提取", "视频文稿提取"),
    (r"项目文件", "工程文件"),
    (r"令牌", "Token"),
)

_URL_RE = re.compile(r"^(?:https?://|file://|ui://)\S+$", re.IGNORECASE)
_WIN_PATH_RE = re.compile(r"^[A-Za-z]:[\\/].*$")
_UNIX_PATH_RE = re.compile(r"^/(?:[^/\s]+/)*[^/\s]+$")
_UUID_RE = re.compile(
    r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$",
    re.IGNORECASE,
)
_ASCII_WORD_RE = re.compile(r"[A-Za-z]{2,}")
_CAPS_PREFIX_RE = re.compile(r"^([A-Z][A-Z0-9_-]{1,15})\s*[:：]\s*(.+)$")
_TRANSLATED_PREFIX_RE = re.compile(r"^[^:：\n]{1,24}\s*[:：]\s*(.+)$")

_FAILED_BACKOFF: dict[str, float] = {}


def has_cjk(text: str) -> bool:
    """Return True when text contains at least one CJK unified ideograph."""
    if not text:
        return False
    return any("\u4e00" <= ch <= "\u9fff" for ch in text)


def needs_translation(clean_title: str) -> bool:
    """Return True if a badge-stripped title is English prose suitable for Chinese translation."""
    s = strip_status_badges(clean_title or "").strip()
    if not s or has_cjk(s):
        return False
    if _URL_RE.match(s) or _WIN_PATH_RE.match(s) or _UNIX_PATH_RE.match(s) or _UUID_RE.match(s):
        return False
    return bool(_ASCII_WORD_RE.search(s))


def post_process_translation(text: str, original: str = "") -> str:
    """Normalize quotes, whitespace, status badges, and technical terminology in translated text."""
    if not text:
        return ""
    res = " ".join(text.strip().strip("\"'").split())
    res = strip_status_badges(res)
    for pattern, repl in TERM_REPLACEMENTS:
        res = re.sub(pattern, repl, res)
    res = " ".join(res.split()).strip()

    orig_clean = strip_status_badges(original or "").strip()
    caps_match = _CAPS_PREFIX_RE.match(orig_clean)
    if caps_match and res:
        prefix = caps_match.group(1)
        if not res.upper().startswith(prefix):
            tr_match = _TRANSLATED_PREFIX_RE.match(res)
            if tr_match:
                res = f"{prefix}：{tr_match.group(1).strip()}"
    return res


def _read_json_dict(path: str) -> dict[str, str]:
    if not path or not os.path.isfile(path):
        return {}
    try:
        with open(path, encoding="utf-8-sig") as fp:
            raw = json.load(fp)
        if isinstance(raw, dict):
            return {str(k): str(v) for k, v in raw.items() if isinstance(k, str) and isinstance(v, str)}
    except (OSError, ValueError):
        pass
    return {}


def save_translation_cache(data_dir: str, cache: dict[str, str]) -> None:
    """Atomically persist translation cache under data_dir."""
    os.makedirs(data_dir, exist_ok=True)
    path = os.path.join(data_dir, TRANSLATION_CACHE_FILENAME)
    tmp = f"{path}.{os.getpid()}.tmp"
    try:
        with open(tmp, "w", encoding="utf-8") as fp:
            json.dump(cache, fp, ensure_ascii=False, indent=2)
        os.replace(tmp, path)
    except OSError:
        try:
            if os.path.exists(tmp):
                os.remove(tmp)
        except OSError:
            pass


def _migrate_legacy_cache(legacy_path: str) -> dict[str, str]:
    raw = _read_json_dict(legacy_path)
    migrated: dict[str, str] = {}
    for raw_key, raw_val in raw.items():
        clean_key = " ".join(strip_status_badges(raw_key).split()).strip()
        if not clean_key or has_cjk(clean_key) or not needs_translation(clean_key):
            continue
        clean_val = post_process_translation(raw_val, original=clean_key)
        if not clean_val or clean_val == clean_key:
            continue
        migrated[clean_key] = clean_val
    return migrated


def load_translation_cache(
    data_dir: str,
    legacy_path: str | None = None,
) -> dict[str, str]:
    """Load translations_cache.json from data_dir, migrating legacy plugin cache on first run."""
    path = os.path.join(data_dir, TRANSLATION_CACHE_FILENAME)
    if os.path.isfile(path):
        return _read_json_dict(path)

    src_legacy = legacy_path if legacy_path is not None else LEGACY_CACHE_PATH
    migrated = _migrate_legacy_cache(src_legacy)
    if migrated:
        save_translation_cache(data_dir, migrated)
        log_msg(data_dir, f"Migrated {len(migrated)} cached translations from legacy plugin")
    return migrated


def _default_google_translate_single(text: str, timeout: float) -> str:
    url = (
        "https://translate.googleapis.com/translate_a/single"
        "?client=gtx&sl=auto&tl=zh-CN&dt=t&q=" + urllib.parse.quote(text)
    )
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    parts = [part[0] for part in (data[0] or []) if isinstance(part, list) and part and part[0]]
    return "".join(parts).strip()


def _default_google_translate(lines: list[str], timeout: float) -> list[str]:
    if not lines:
        return []
    combined = "\n".join(lines)
    translated_text = _default_google_translate_single(combined, timeout)
    split_lines = [ln.strip() for ln in translated_text.split("\n")]
    if len(split_lines) == len(lines):
        return split_lines
    if len(lines) == 1:
        return [translated_text.strip()]
    return [_default_google_translate_single(item, timeout) for item in lines]


def translate_clean_titles(
    titles: Sequence[str],
    data_dir: str,
    allow_network: bool = True,
    timeout: float = 5.0,
    max_batch: int = 10,
    translate_fn: Callable[[list[str], float], list[str]] | None = None,
) -> dict[str, str]:
    """Translate unique badge-stripped English titles to Simplified Chinese using disk cache + backoff."""
    unique_targets: list[str] = []
    seen: set[str] = set()
    for raw in titles:
        clean = " ".join(strip_status_badges(raw or "").split()).strip()
        if clean and clean not in seen and needs_translation(clean):
            seen.add(clean)
            unique_targets.append(clean)

    if not unique_targets:
        return {}

    cache = load_translation_cache(data_dir)
    results: dict[str, str] = {}
    now = time.monotonic()
    to_query: list[str] = []

    for orig in unique_targets:
        cached = cache.get(orig)
        if cached:
            processed = post_process_translation(cached, original=orig)
            if processed and processed != orig:
                results[orig] = processed
            continue
        if not allow_network:
            continue
        blocked_until = _FAILED_BACKOFF.get(orig, 0.0)
        if blocked_until > now:
            continue
        to_query.append(orig)

    if not to_query or not allow_network:
        return results

    batch = to_query[: max(1, int(max_batch))]
    caller = translate_fn or _default_google_translate
    try:
        translated_lines = caller(batch, timeout)
        if len(translated_lines) != len(batch):
            if len(batch) > 1:
                resolved: list[str] = []
                for item in batch:
                    sub = caller([item], timeout)
                    resolved.append(sub[0] if sub else item)
                translated_lines = resolved
            else:
                translated_lines = [translated_lines[0] if translated_lines else batch[0]]

        cache_dirty = False
        for orig, raw_zh in zip(batch, translated_lines):
            processed = post_process_translation(raw_zh, original=orig)
            if processed and processed != orig and has_cjk(processed):
                cache[orig] = processed
                results[orig] = processed
                _FAILED_BACKOFF.pop(orig, None)
                cache_dirty = True
            else:
                _FAILED_BACKOFF[orig] = time.monotonic() + FAILED_BACKOFF_SEC
        if cache_dirty:
            save_translation_cache(data_dir, cache)
    except Exception as exc:
        retry_at = time.monotonic() + FAILED_BACKOFF_SEC
        for orig in batch:
            _FAILED_BACKOFF[orig] = retry_at
        log_msg(data_dir, f"Auto-translate network error: {exc}")

    return results
