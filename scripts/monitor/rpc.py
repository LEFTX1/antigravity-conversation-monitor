"""Antigravity Language Server discovery and Connect RPC helpers."""

from __future__ import annotations

import json
import os
import struct
import time
import urllib.error
import urllib.request
from typing import Any

from .config import get_data_dir

_LS_CACHE: dict[str, Any] = {"addr": None, "csrf": None, "ts": 0.0}


def _build_rpc_headers(csrf: str) -> dict[str, str]:
    return {
        "Content-Type": "application/json",
        "Connect-Protocol-Version": "1",
        "x-antigravity-csrf-token": csrf,
        "x-codeium-csrf-token": csrf,
    }


def _probe_ls_endpoint(addr: str, csrf: str) -> bool:
    try:
        health_req = urllib.request.Request(f"http://{addr}/healthz", method="GET")
        with urllib.request.urlopen(health_req, timeout=0.6) as resp:
            if resp.status != 200:
                return False

        rpc_req = urllib.request.Request(
            f"http://{addr}/product.v1.ConversationService/GetConversation",
            data=b'{"conversationId":"00000000-0000-0000-0000-000000000000"}',
            headers=_build_rpc_headers(csrf),
        )
        try:
            with urllib.request.urlopen(rpc_req, timeout=0.8) as resp2:
                return resp2.status == 200
        except urllib.error.HTTPError as err:
            return err.code not in (401, 403)
    except Exception:
        return False


def _save_endpoint_hint(data_dir: str | None, addr: str, csrf: str) -> None:
    try:
        path = os.path.join(get_data_dir(data_dir), "ls_endpoint.json")
        tmp = f"{path}.{os.getpid()}.tmp"
        with open(tmp, "w", encoding="utf-8") as fp:
            json.dump({"addr": addr, "csrf": csrf, "ts": time.time()}, fp)
        os.replace(tmp, path)
    except OSError:
        pass


def find_language_server_info(
    force_refresh: bool = False,
    data_dir: str | None = None,
) -> tuple[str | None, str | None]:
    """Locate the active Antigravity Language Server HTTP address and CSRF token."""
    env_addr = os.environ.get("ANTIGRAVITY_LS_ADDRESS")
    env_csrf = os.environ.get("ANTIGRAVITY_CSRF_TOKEN")
    if env_addr and env_csrf:
        addr = env_addr.replace("localhost:", "127.0.0.1:")
        _save_endpoint_hint(data_dir, addr, env_csrf)
        return addr, env_csrf

    now = time.monotonic()
    if not force_refresh and _LS_CACHE["addr"] and _LS_CACHE["csrf"] and (now - _LS_CACHE["ts"] < 60.0):
        return _LS_CACHE["addr"], _LS_CACHE["csrf"]

    try:
        hint_path = os.path.join(get_data_dir(data_dir), "ls_endpoint.json")
        if os.path.exists(hint_path):
            with open(hint_path, "r", encoding="utf-8") as fp:
                hint = json.load(fp)
            h_addr = (hint.get("addr") or "").replace("localhost:", "127.0.0.1:")
            h_csrf = hint.get("csrf") or ""
            if h_addr and h_csrf and _probe_ls_endpoint(h_addr, h_csrf):
                _LS_CACHE.update({"addr": h_addr, "csrf": h_csrf, "ts": now})
                return h_addr, h_csrf
    except (OSError, ValueError):
        pass

    home = os.path.expanduser("~")
    daemon_dirs = (
        os.path.join(home, ".gemini", "antigravity", "daemon"),
        os.path.join(home, ".gemini", "antigravity-ide", "daemon"),
    )
    candidates: list[tuple[float, str]] = []
    for ddir in daemon_dirs:
        if not os.path.isdir(ddir):
            continue
        try:
            for name in os.listdir(ddir):
                if not name.endswith(".json"):
                    continue
                fpath = os.path.join(ddir, name)
                try:
                    candidates.append((os.path.getmtime(fpath), fpath))
                except OSError:
                    continue
        except OSError:
            continue

    candidates.sort(reverse=True)
    for _, fpath in candidates[:12]:
        try:
            with open(fpath, "r", encoding="utf-8") as fp:
                info = json.load(fp)
            port = info.get("httpPort")
            csrf = info.get("csrfToken")
            if not port or not csrf:
                continue
            addr = f"127.0.0.1:{port}"
            if _probe_ls_endpoint(addr, csrf):
                _LS_CACHE.update({"addr": addr, "csrf": csrf, "ts": now})
                _save_endpoint_hint(data_dir, addr, csrf)
                return addr, csrf
        except (OSError, ValueError):
            continue

    return None, None


def rpc_conversation(
    method: str,
    payload: dict[str, Any],
    addr: str | None = None,
    csrf: str | None = None,
) -> dict[str, Any]:
    """Invoke a ConversationService Connect JSON RPC method with one endpoint retry."""
    if not addr or not csrf:
        addr, csrf = find_language_server_info()
    if not addr or not csrf:
        raise RuntimeError("Antigravity Language Server 未连接")

    url = f"http://{addr}/product.v1.ConversationService/{method}"
    body = json.dumps(payload, ensure_ascii=False).encode("utf-8")

    try:
        req = urllib.request.Request(url, data=body, headers=_build_rpc_headers(csrf))
        with urllib.request.urlopen(req, timeout=15) as resp:
            raw = resp.read().decode("utf-8")
            return json.loads(raw) if raw else {}
    except urllib.error.URLError:
        has_env = bool(os.environ.get("ANTIGRAVITY_LS_ADDRESS") and os.environ.get("ANTIGRAVITY_CSRF_TOKEN"))
        if not has_env:
            addr2, csrf2 = find_language_server_info(force_refresh=True)
            if addr2 and csrf2 and (addr2 != addr or csrf2 != csrf):
                url2 = f"http://{addr2}/product.v1.ConversationService/{method}"
                req2 = urllib.request.Request(url2, data=body, headers=_build_rpc_headers(csrf2))
                with urllib.request.urlopen(req2, timeout=15) as resp2:
                    raw2 = resp2.read().decode("utf-8")
                    return json.loads(raw2) if raw2 else {}
        raise


def list_all_conversations(
    addr: str,
    csrf: str,
    page_size: int = 50,
    max_pages: int = 1,
) -> list[dict[str, Any]]:
    """Fetch top-level, non-archived conversations from ConversationService."""
    items: list[dict[str, Any]] = []
    page_token = ""
    for _ in range(max_pages):
        req_body: dict[str, Any] = {
            "pageSize": page_size,
            "includeArchived": False,
            "parentConversationId": "",
        }
        if page_token:
            req_body["pageToken"] = page_token
        resp = rpc_conversation("ListConversations", req_body, addr, csrf)
        items.extend(resp.get("conversations") or [])
        page_token = resp.get("nextPageToken") or ""
        if not page_token:
            break
    return items


def is_child_conversation(conv: dict[str, Any] | None) -> bool:
    """Return True if the conversation belongs to a spawned subagent."""
    if not conv:
        return False
    cid = conv.get("id") or ""
    meta = conv.get("metadata") or {}
    if meta.get("parentConversationId"):
        return True
    root_id = meta.get("rootConversationId") or ""
    return bool(root_id and cid and root_id != cid)


def stream_agent_state_snapshot(
    cid: str,
    addr: str | None = None,
    csrf: str | None = None,
    timeout: float = 2.0,
) -> dict[str, Any]:
    """Fetch the initial AgentStateUpdate frame (with zero-step bounds) via Connect streaming."""
    if not cid:
        return {}
    if not addr or not csrf:
        addr, csrf = find_language_server_info()
    if not addr or not csrf:
        return {}

    url = f"http://{addr}/exa.language_server_pb.LanguageServerService/StreamAgentStateUpdates"
    payload = {
        "conversationId": cid,
        "initialStepsPageBounds": {"startIndex": 0, "endIndexExclusive": 0},
        "initialGeneratorMetadatasPageBounds": {"startIndex": 0, "endIndexExclusive": 0},
        "initialExecutorMetadatasPageBounds": {"startIndex": 0, "endIndexExclusive": 0},
        "disableRehydration": True,
    }
    raw_json = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    frame = struct.pack(">BI", 0, len(raw_json)) + raw_json
    headers = {
        "Content-Type": "application/connect+json",
        "Connect-Protocol-Version": "1",
        "x-antigravity-csrf-token": csrf,
        "x-codeium-csrf-token": csrf,
    }
    try:
        req = urllib.request.Request(url, data=frame, headers=headers)
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            hdr = resp.read(5)
            if len(hdr) != 5:
                return {}
            flags, length = struct.unpack(">BI", hdr)
            if flags != 0 or length <= 0:
                return {}
            body = resp.read(length).decode("utf-8", errors="ignore")
            obj = json.loads(body)
            upd = obj.get("update")
            return upd if isinstance(upd, dict) else {}
    except Exception:
        return {}


def extract_queued_user_messages(agent_state_update: dict[str, Any] | None) -> list[dict[str, Any]]:
    """Return user-visible queued messages from an AgentStateUpdate payload."""
    if not isinstance(agent_state_update, dict):
        return []
    pam = (agent_state_update.get("pendingAgentMessagesUpdate") or {}).get("pendingAgentMessages") or []
    queued: list[dict[str, Any]] = []
    for item in pam:
        if not isinstance(item, dict) or item.get("hideFromUser"):
            continue
        if item.get("sender") == "user" or bool(item.get("stepPayload")):
            queued.append(item)
    return queued


def _rpc_ls_service(
    method: str,
    payload: dict[str, Any] | None = None,
    addr: str | None = None,
    csrf: str | None = None,
    timeout: float = 3.0,
) -> dict[str, Any] | None:
    """Invoke a LanguageServerService Connect JSON RPC method, or None on error."""
    if not addr or not csrf:
        addr, csrf = find_language_server_info()
    if not addr or not csrf:
        return None

    url = f"http://{addr}/exa.language_server_pb.LanguageServerService/{method}"
    body = json.dumps(payload or {}, ensure_ascii=False).encode("utf-8")
    try:
        req = urllib.request.Request(url, data=body, headers=_build_rpc_headers(csrf))
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="ignore")
            data = json.loads(raw) if raw else {}
            return data if isinstance(data, dict) else {}
    except Exception:
        return None


def list_background_tasks(
    addr: str | None = None,
    csrf: str | None = None,
    timeout: float = 3.0,
) -> dict[str, list[dict[str, Any]]]:
    """Fetch currently running background tasks grouped by conversation ID."""
    data = _rpc_ls_service("ListBackgroundTasks", {}, addr, csrf, timeout)
    if not data:
        return {}

    grouped: dict[str, list[dict[str, Any]]] = {}
    for entry in data.get("tasks") or []:
        if not isinstance(entry, dict):
            continue
        cid = entry.get("conversationId") or ""
        task = entry.get("task") or {}
        if not cid or not isinstance(task, dict):
            continue
        grouped.setdefault(cid, []).append(
            {
                "taskId": task.get("taskId") or "",
                "toolName": task.get("toolName") or "",
                "summary": task.get("toolSummary") or task.get("toolName") or "后台任务",
                "isDaemon": bool(task.get("isDaemon", False)),
                "startTime": task.get("startTime") or "",
            }
        )
    return grouped


def list_cascade_trajectories(
    addr: str | None = None,
    csrf: str | None = None,
    timeout: float = 3.0,
) -> dict[str, dict[str, Any]] | None:
    """Fetch trajectory summaries keyed by conversation ID, or None if unavailable."""
    data = _rpc_ls_service("GetAllCascadeTrajectories", {}, addr, csrf, timeout)
    if data is None:
        return None
    summaries = data.get("trajectorySummaries") or {}
    if not isinstance(summaries, dict):
        return {}
    return {
        cid: summary
        for cid, summary in summaries.items()
        if cid and isinstance(summary, dict)
    }
