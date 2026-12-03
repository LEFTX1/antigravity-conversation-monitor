"""CLI and lifecycle hook entrypoint for Antigravity conversation monitor."""

from __future__ import annotations

import json
import os
import sys

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
if SCRIPT_DIR not in sys.path:
    sys.path.insert(0, SCRIPT_DIR)

from monitor import (  # noqa: E402
    get_data_dir,
    get_snapshot,
    restore_all_managed,
    run_hook,
    sync_all,
    translate_all_titles,
)


def main(argv: list[str] | None = None) -> None:
    """Dispatch CLI flags (--hook, --restore, --snapshot, --translate, or one-shot sync)."""
    args = argv if argv is not None else sys.argv[1:]
    if "--hook" in args:
        run_hook()
    elif "--restore" in args:
        print(json.dumps(restore_all_managed(get_data_dir()), ensure_ascii=False, indent=2))
    elif "--snapshot" in args:
        print(json.dumps(get_snapshot(get_data_dir()), ensure_ascii=False, indent=2))
    elif "--translate" in args:
        print(json.dumps(translate_all_titles(get_data_dir()), ensure_ascii=False, indent=2))
    else:
        print(json.dumps(sync_all(get_data_dir()), ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
