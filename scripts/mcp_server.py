"""FastMCP stdio server and MCP App host for Antigravity conversation status monitoring."""

from __future__ import annotations

import argparse
import os
import sys
import threading
import time
from typing import Any

try:
    from mcp import types
    from mcp.server.fastmcp import FastMCP
except ImportError as exc:  # pragma: no cover - runtime dependency check
    raise SystemExit("Missing 'mcp' package. Install it with: python -m pip install 'mcp>=1.2.0'") from exc

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
PLUGIN_ROOT = os.path.dirname(SCRIPT_DIR)
if SCRIPT_DIR not in sys.path:
    sys.path.insert(0, SCRIPT_DIR)

import monitor  # noqa: E402

APP_URI = "ui://conversation-monitor/app.html"
UI_HTML_PATH = os.path.join(PLUGIN_ROOT, "ui", "app.html")
DEFAULT_HTML_OVERRIDE = os.environ.get("CONVERSATION_MONITOR_HTML")

PANE_META: dict[str, Any] = {
    "ui": {"resourceUri": APP_URI},
    "com.google.antigravity/ui": {
        "entrypoints": [
            {"type": "aux_pane", "title": "对话状态监控"},
            {"type": "global", "title": "对话状态监控"},
        ]
    },
}
APP_ONLY_META: dict[str, Any] = {"ui": {"visibility": ["app"]}}


class _SnapshotCache:
    """Thread-safe short-TTL snapshot cache shared between MCP tools and poller."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._data: dict[str, Any] | None = None
        self._ts: float = 0.0

    def get(self, max_age: float, refresh_event: threading.Event) -> dict[str, Any] | None:
        with self._lock:
            if self._data is None:
                return None
            age = time.monotonic() - self._ts
            if age > max_age:
                return None
            if age > 2.5:
                refresh_event.set()
            return self._data

    def set(self, snap: dict[str, Any]) -> None:
        with self._lock:
            self._data = snap
            self._ts = time.monotonic()


DATA_DIR = monitor.get_data_dir()
SERVER_VERSION = str(monitor.updater.BOOT_VERSION or monitor.updater.read_local_manifest(PLUGIN_ROOT).get("version") or "").strip()
mcp = FastMCP("conversation-monitor")
_SNAPSHOT_CACHE = _SnapshotCache()
_REFRESH_EVENT = threading.Event()


def _refresh_snapshot(force_sync: bool = False) -> dict[str, Any]:
    if force_sync:
        monitor.sync_all(DATA_DIR)
    snap = monitor.get_snapshot(DATA_DIR)
    if SERVER_VERSION:
        snap["server_version"] = SERVER_VERSION
    _SNAPSHOT_CACHE.set(snap)
    return snap


def _get_cached_or_fresh(max_age: float = 8.0) -> dict[str, Any]:
    cached = _SNAPSHOT_CACHE.get(max_age=max_age, refresh_event=_REFRESH_EVENT)
    if cached is not None:
        return cached
    return _refresh_snapshot(force_sync=False)


def _format_summary_text(snap: dict[str, Any]) -> str:
    if not snap.get("connected"):
        return f"当前未连接到 Antigravity Language Server：{snap.get('error', '未知错误')}"
    counts = snap.get("counts") or {}
    convs = snap.get("conversations") or []
    running = [c for c in convs if c.get("runState") == "RUN_STATE_RUNNING"]
    interrupted = [c for c in convs if c.get("interrupted")]
    tasks = [c for c in convs if c.get("hasBackgroundTask")]
    lines = [
        f"对话状态监控：运行中 {counts.get('running', 0)} 个，"
        f"中断/待发 {counts.get('interrupted', 0)} 个，"
        f"后台任务 {counts.get('tasks', 0)} 个，"
        f"已置顶 {counts.get('pinned', 0)} 个，共 {len(convs)} 个对话。"
    ]
    if running:
        lines.append("正在运行的对话：" + "、".join(c.get("title", c.get("id", "")[:8]) for c in running[:8]))
    if interrupted:
        lines.append("异常中断/待发的对话：" + "、".join(c.get("title", c.get("id", "")[:8]) for c in interrupted[:8]))
    if tasks:
        lines.append("存在后台任务的对话：" + "、".join(c.get("title", c.get("id", "")[:8]) for c in tasks[:8]))
    return "\n".join(lines)


def _tool_result(snap: dict[str, Any]) -> types.CallToolResult:
    return types.CallToolResult(
        content=[types.TextContent(type="text", text=_format_summary_text(snap))],
        structuredContent=snap,
    )


@mcp.resource(
    APP_URI,
    name="对话状态监控面板",
    description="展示实时运行状态、自动置顶与中断状态标识的交互式看板。",
    mime_type="text/html;profile=mcp-app",
    meta={"ui": {"prefersBorder": False}},
)
def monitor_app_html() -> str:
    """Serve the interactive MCP App HTML bundle."""
    html_path = DEFAULT_HTML_OVERRIDE or UI_HTML_PATH
    with open(html_path, "r", encoding="utf-8") as fp:
        return fp.read()


@mcp.tool(
    name="open_conversation_monitor",
    title="打开对话状态监控面板",
    description="打开实时对话状态监控看板，显示运行中 🟢、中断/队列待发/草稿 🟡、后台任务 🔵、自动置顶与英文标题自动汉化状态。",
    meta=PANE_META,
)
def open_conversation_monitor() -> types.CallToolResult:
    """Open the MCP App conversation monitor pane."""
    _REFRESH_EVENT.set()
    return _tool_result(_get_cached_or_fresh(max_age=10.0))


@mcp.tool(
    name="get_monitor_snapshot",
    title="获取对话状态监控快照",
    description="供界面轮询刷新所有对话的实时运行、中断、队列待发、后台任务与置顶状态。",
    meta=APP_ONLY_META,
)
def get_monitor_snapshot() -> types.CallToolResult:
    """Return cached or fresh monitor snapshot for the UI poll loop."""
    return _tool_result(_get_cached_or_fresh(max_age=8.0))


@mcp.tool(
    name="sync_now",
    title="立即同步对话置顶与状态标识",
    description="立即扫描全部对话并同步运行中置顶、🟢 运行标、🟡 中断/待发标、🔵 后台任务标与英文标题自动汉化。",
)
def sync_now() -> types.CallToolResult:
    """Trigger an immediate full reconciliation pass."""
    return _tool_result(_refresh_snapshot(force_sync=True))


@mcp.tool(
    name="set_monitor_config",
    title="配置运行置顶、状态圆点与自动汉化",
    description="开关自动置顶、点击切换后取消置顶(unpin_after_view)、运行中 🟢 标题标、后台任务 🔵 标题标、中断/队列待发/草稿 🟡 标题标、🟡 显示位置（left/right）与英文标题自动汉化(auto_translate)。",
)
def set_monitor_config(
    auto_pin: bool | None = None,
    unpin_after_view: bool | None = None,
    title_badge: bool | None = None,
    interrupted_badge: bool | None = None,
    interrupted_badge_pos: str | None = None,
    task_badge: bool | None = None,
    auto_translate: bool | None = None,
) -> types.CallToolResult:
    """Update plugin configuration and apply immediately."""
    monitor.update_config(
        DATA_DIR,
        auto_pin=auto_pin,
        unpin_after_view=unpin_after_view,
        title_badge=title_badge,
        interrupted_badge=interrupted_badge,
        interrupted_badge_pos=interrupted_badge_pos,
        task_badge=task_badge,
        auto_translate=auto_translate,
    )
    return _tool_result(_refresh_snapshot(force_sync=False))


@mcp.tool(
    name="translate_titles",
    title="立即汉化英文对话标题",
    description="扫描全部对话，将英文标题自动翻译为自然简体中文（自动保留 🟢/🔵/🟡 状态标）。",
)
def translate_titles() -> types.CallToolResult:
    """Scan conversations and translate English titles into Simplified Chinese."""
    res = monitor.translate_all_titles(DATA_DIR)
    snap = _refresh_snapshot(force_sync=False)
    snap["translateResult"] = res
    if not res.get("ok"):
        return types.CallToolResult(
            isError=True,
            content=[types.TextContent(type="text", text=f"汉化失败：{res.get('error', '未知错误')}")],
            structuredContent=snap,
        )
    cnt = int(res.get("translated") or 0)
    scanned = int(res.get("scanned") or 0)
    if cnt > 0:
        preview = "；".join(f"{it['from']} → {it['to']}" for it in (res.get("items") or [])[:5])
        msg = f"已扫描 {scanned} 个对话，成功汉化 {cnt} 个英文标题：{preview}"
    else:
        msg = f"已扫描 {scanned} 个对话，所有对话标题均已为中文。"
    return types.CallToolResult(
        content=[types.TextContent(type="text", text=msg)],
        structuredContent=snap,
    )


@mcp.tool(
    name="clear_interrupted",
    title="清除中断 🟡 标记",
    description="清除指定对话（或全部对话）因额度/网络中断产生的 🟡 黄色圆点标记。",
)
def clear_interrupted(conversation_id: str | None = None) -> types.CallToolResult:
    """Dismiss interruption markers for a specific conversation or all conversations."""
    monitor.clear_interrupted(DATA_DIR, cid=conversation_id)
    return _tool_result(_refresh_snapshot(force_sync=False))


@mcp.tool(
    name="toggle_pin",
    title="手动置顶或取消置顶指定对话",
    description="在看板中手动置顶或取消置顶某个对话（不会在运行结束时被自动取消）。",
    meta=APP_ONLY_META,
)
def toggle_pin(conversation_id: str, pinned: bool) -> types.CallToolResult:
    """Set manual pin state for a conversation from the UI."""
    monitor.set_manual_pin(DATA_DIR, conversation_id, pinned)
    return _tool_result(_refresh_snapshot(force_sync=False))


@mcp.tool(
    name="restore_all",
    title="还原插件自动置顶与状态圆点",
    description="取消所有由本插件自动设置的置顶并清除标题上的 🟢/🔵/🟡 状态圆点。",
)
def restore_all() -> types.CallToolResult:
    """Restore all plugin-managed pins and strip all status badges."""
    monitor.restore_all_managed(DATA_DIR)
    return _tool_result(_refresh_snapshot(force_sync=False))


@mcp.tool(
    name="check_plugin_update",
    title="检查插件版本更新",
    description="检查 GitHub 仓库是否存在新版本，用于界面展示 NEW 徽标与更新摘要。",
    meta=APP_ONLY_META,
)
def check_plugin_update(force: bool = False) -> types.CallToolResult:
    """Check remote GitHub plugin.json for newer versions."""
    info = monitor.check_plugin_update(DATA_DIR, force=bool(force))
    txt = (
        f"发现新版 v{info.get('latest_version')}（当前 v{info.get('current_version')}）"
        if info.get("has_update")
        else f"当前版本 v{info.get('current_version')}"
    )
    return types.CallToolResult(
        content=[types.TextContent(type="text", text=txt)],
        structuredContent=info,
    )


@mcp.tool(
    name="apply_plugin_update",
    title="一键安装插件更新",
    description="从 GitHub 拉取最新版本并安全更新本地插件文件（保留 data/ 配置与日志）。",
    meta=APP_ONLY_META,
)
def apply_plugin_update() -> types.CallToolResult:
    """Download and apply the latest plugin version from GitHub while preserving data/."""
    res = monitor.apply_plugin_update(DATA_DIR)
    return types.CallToolResult(
        isError=not bool(res.get("ok")),
        content=[types.TextContent(type="text", text=str(res.get("message") or res.get("error") or ""))],
        structuredContent=res,
    )


def _background_poller(stop_event: threading.Event) -> None:
    last_err = ""
    while not stop_event.is_set():
        try:
            res = monitor.sync_all(DATA_DIR)
            if res.get("ok"):
                last_err = ""
                _refresh_snapshot(force_sync=False)
            else:
                err = str(res.get("error") or "")
                if err != last_err:
                    monitor.log_msg(DATA_DIR, f"Poller status: {err}")
                    last_err = err
        except Exception as exc:
            err = str(exc)
            if err != last_err:
                monitor.log_msg(DATA_DIR, f"Poller error: {err}")
                last_err = err

        interval = 2.5
        try:
            cfg = monitor.load_state(DATA_DIR).get("config") or {}
            interval = max(2.0, float(cfg.get("poll_interval", 2.5)))
        except Exception:
            pass
        _REFRESH_EVENT.wait(interval)
        _REFRESH_EVENT.clear()


def main(argv: list[str] | None = None) -> None:
    """Start the background poller thread and run the FastMCP stdio server."""
    global DATA_DIR
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--data_dir", default=None)
    args, _ = parser.parse_known_args(argv)
    DATA_DIR = monitor.get_data_dir(args.data_dir)

    stop_event = threading.Event()
    poller = threading.Thread(target=_background_poller, args=(stop_event,), daemon=True)
    poller.start()
    try:
        mcp.run(transport="stdio")
    finally:
        stop_event.set()
        _REFRESH_EVENT.set()
        poller.join(timeout=2.0)


if __name__ == "__main__":
    main()
