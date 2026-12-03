"""Configuration, logging, cross-platform file locking, and atomic state storage."""

from __future__ import annotations

import json
import os
import sys
import time
from collections.abc import Iterator
from contextlib import contextmanager
from datetime import datetime
from typing import Any

if sys.platform == "win32":
    import msvcrt
else:
    import fcntl

PLUGIN_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

RUNNING_STATES = frozenset({"RUN_STATE_RUNNING"})
CANCELLING_STATES = frozenset({"RUN_STATE_CANCELLING"})
ACTIVE_STATES = RUNNING_STATES | CANCELLING_STATES

APP_DATA_ROOTS: tuple[str, ...] = (
    os.path.join(os.path.expanduser("~"), ".gemini", "antigravity"),
    os.path.join(os.path.expanduser("~"), ".gemini", "antigravity-ide"),
    os.path.join(os.path.expanduser("~"), ".gemini", "antigravity-cli"),
)


def _default_app_storage_paths() -> tuple[str, ...]:
    if sys.platform == "win32":
        roaming = os.environ.get("APPDATA") or os.path.join(os.path.expanduser("~"), "AppData", "Roaming")
        return (
            os.path.join(roaming, "Antigravity", "app_storage.json"),
            os.path.join(roaming, "Antigravity IDE", "app_storage.json"),
        )
    if sys.platform == "darwin":
        support = os.path.join(os.path.expanduser("~"), "Library", "Application Support")
        return (
            os.path.join(support, "Antigravity", "app_storage.json"),
            os.path.join(support, "Antigravity IDE", "app_storage.json"),
        )
    cfg_home = os.environ.get("XDG_CONFIG_HOME") or os.path.join(os.path.expanduser("~"), ".config")
    return (
        os.path.join(cfg_home, "Antigravity", "app_storage.json"),
        os.path.join(cfg_home, "Antigravity IDE", "app_storage.json"),
    )


APP_STORAGE_PATHS: tuple[str, ...] = _default_app_storage_paths()

LOG_MAX_BYTES = 512 * 1024
STATE_TTL_SEC = 60.0
STOP_GRACE_SEC = 3.0
PENDING_SETTLE_SEC = 2.5
RECENT_TAIL_WINDOW_SEC = 86400.0

DEFAULT_CONFIG: dict[str, Any] = {
    "auto_pin": True,
    "unpin_after_view": True,
    "title_badge": True,
    "running_prefix": "🟢 ",
    "interrupted_badge": True,
    "interrupted_symbol": "🟡",
    "interrupted_badge_pos": "left",
    "task_badge": True,
    "task_symbol": "🔵",
    "auto_translate": True,
    "poll_interval": 2.5,
}


def get_data_dir(explicit_dir: str | None = None) -> str:
    """Resolve and ensure the writable plugin data directory."""
    data_dir = explicit_dir or os.environ.get("PLUGIN_DATA") or os.path.join(PLUGIN_ROOT, "data")
    os.makedirs(data_dir, exist_ok=True)
    return data_dir


def log_msg(data_dir: str, msg: str) -> None:
    """Append a timestamped log line with simple 512 KB rotation."""
    try:
        log_path = os.path.join(data_dir, "monitor.log")
        if os.path.exists(log_path) and os.path.getsize(log_path) > LOG_MAX_BYTES:
            backup = os.path.join(data_dir, "monitor.log.old")
            if os.path.exists(backup):
                os.remove(backup)
            os.replace(log_path, backup)
        ts = datetime.now().strftime("%Y-%m-%d %H:%M:%S")
        with open(log_path, "a", encoding="utf-8") as fp:
            fp.write(f"[{ts}] {msg}\n")
    except OSError:
        pass


@contextmanager
def state_lock(data_dir: str, timeout_sec: float = 2.0) -> Iterator[bool]:
    """Acquire an advisory non-blocking file lock across Windows and POSIX."""
    lock_path = os.path.join(data_dir, "sync.lock")
    fp = open(lock_path, "a+", encoding="utf-8")
    locked = False
    deadline = time.monotonic() + timeout_sec
    try:
        while True:
            try:
                if sys.platform == "win32":
                    fp.seek(0)
                    msvcrt.locking(fp.fileno(), msvcrt.LK_NBLCK, 1)
                else:
                    fcntl.flock(fp.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                locked = True
                break
            except OSError:
                if time.monotonic() >= deadline:
                    break
                time.sleep(0.05)
        yield locked
    finally:
        if locked:
            try:
                if sys.platform == "win32":
                    fp.seek(0)
                    msvcrt.locking(fp.fileno(), msvcrt.LK_UNLCK, 1)
                else:
                    fcntl.flock(fp.fileno(), fcntl.LOCK_UN)
            except OSError:
                pass
        fp.close()


def default_state() -> dict[str, Any]:
    """Return a clean initial plugin state structure."""
    return {
        "config": dict(DEFAULT_CONFIG),
        "managed_pins": [],
        "pin_watch": {},
        "managed_titles": {},
        "active_runs": {},
        "stop_grace": {},
        "interrupted": {},
        "dismissed_interruptions": {},
        "clean_stop": {},
        "user_canceled": {},
        "pending_interrupt_check": {},
        "last_sync_at": None,
    }


def load_state(data_dir: str) -> dict[str, Any]:
    """Load persisted state.json, migrating config keys and dropping removed legacy keys."""
    state_path = os.path.join(data_dir, "state.json")
    if not os.path.exists(state_path):
        return default_state()

    try:
        with open(state_path, "r", encoding="utf-8") as fp:
            raw = json.load(fp)
    except (OSError, ValueError) as exc:
        log_msg(data_dir, f"Failed to load state.json: {exc}")
        return default_state()

    if not isinstance(raw, dict):
        return default_state()

    base = default_state()
    raw_cfg = raw.get("config")
    if isinstance(raw_cfg, dict):
        for key in DEFAULT_CONFIG:
            if key in raw_cfg:
                base["config"][key] = raw_cfg[key]

    if base["config"].get("interrupted_badge_pos") not in ("left", "right"):
        base["config"]["interrupted_badge_pos"] = "left"

    base["managed_pins"] = list(dict.fromkeys(raw.get("managed_pins") or []))
    for dict_key in (
        "pin_watch",
        "managed_titles",
        "active_runs",
        "stop_grace",
        "interrupted",
        "dismissed_interruptions",
        "clean_stop",
        "user_canceled",
        "pending_interrupt_check",
    ):
        val = raw.get(dict_key)
        base[dict_key] = dict(val) if isinstance(val, dict) else {}

    base["last_sync_at"] = raw.get("last_sync_at")
    return base


def save_state(data_dir: str, state: dict[str, Any]) -> None:
    """Atomically persist state.json via a process-scoped temporary file."""
    state_path = os.path.join(data_dir, "state.json")
    tmp_path = f"{state_path}.{os.getpid()}.tmp"
    with open(tmp_path, "w", encoding="utf-8") as fp:
        json.dump(state, fp, ensure_ascii=False, indent=2)
    os.replace(tmp_path, state_path)
