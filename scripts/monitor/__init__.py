"""Public package exports for the Antigravity conversation monitor."""

from .classifier import classify_interruption, compose_title, inspect_tail_interruption, strip_status_badges
from .config import DEFAULT_CONFIG, get_data_dir, load_state, log_msg
from .engine import (
    clear_interrupted,
    get_snapshot,
    restore_all_managed,
    run_hook,
    set_manual_pin,
    sync_all,
    translate_all_titles,
    update_config,
)
from .translator import has_cjk, needs_translation
from .updater import apply_plugin_update, check_plugin_update

__all__ = [
    "DEFAULT_CONFIG",
    "apply_plugin_update",
    "check_plugin_update",
    "classify_interruption",
    "clear_interrupted",
    "compose_title",
    "get_data_dir",
    "get_snapshot",
    "has_cjk",
    "inspect_tail_interruption",
    "load_state",
    "log_msg",
    "needs_translation",
    "restore_all_managed",
    "run_hook",
    "set_manual_pin",
    "strip_status_badges",
    "sync_all",
    "translate_all_titles",
    "update_config",
]
