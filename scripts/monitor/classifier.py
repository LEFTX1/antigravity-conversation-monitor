"""Title badge formatting, quota/network interruption classifier, and tail transcript reader."""

from __future__ import annotations

import json
import os
import re
from collections.abc import Sequence
from datetime import datetime
from typing import Any

from .config import APP_DATA_ROOTS, APP_STORAGE_PATHS, RUNNING_STATES

INTERACTIVE_OR_TERMINAL_TOOLS = frozenset({"finish", "ask_question", "notify_user", "exit_plan_mode"})

_TAIL_CACHE: dict[str, tuple[float, int, list[dict[str, Any]]]] = {}
_DRAFTS_CACHE: dict[str, tuple[float, int, dict[str, str]]] = {}

_CTX_PREFIX_RE = re.compile(r"^(?:\[?[🟠🔴]\s*\d+(?:\.\d+)?[kM]\]?\s*)+")
_CTX_SUFFIX_RE = re.compile(r"(?:\s*\[?[🟠🔴]\s*\d+(?:\.\d+)?[kM]\]?)+$")

_NON_INTERRUPT_RE = re.compile(
    r"user_canceled|user canceled|cancelled by user|prohibited use|content safety|safety filter|"
    r"malformed function call|function call is empty|model output must contain|"
    r"invalid argument|permission denied|tool call denied",
    re.IGNORECASE,
)

_QUOTA_RE = re.compile(
    r"resource_exhausted|resource exhausted|\b429\b|too many requests|rate[\s_-]?limit|"
    r"quota|usage limit|plan limit|limit exceeded|limit reached|exhausted|"
    r"no capacity|capacity available|overloaded|service unavailable|\bunavailable\b|\b503\b|"
    r"credit|billing|token budget|max_token_budget|额度|配额|限流|超限",
    re.IGNORECASE,
)

_NETWORK_RE = re.compile(
    r"unexpected eof|\beof\b|timeout|timed out|deadline exceeded|context deadline|"
    r"tls handshake|dial tcp|read tcp|write tcp|wsarecv|wsasend|forcibly closed|"
    r"closed network connection|connection reset|reset by peer|connection refused|"
    r"broken pipe|network|dns|no such host|unreachable|socket|proxy|"
    r"stream reading error|stream was interrupted|stream interrupted|stream idle|"
    r"request failed|api error|oauth2|failed to fetch|fetch failed|"
    r"econnreset|etimedout|enotfound|ehostunreach|epipe|"
    r"\bcode 500\b|\bcode 502\b|\bcode 504\b|\bhttp 500\b|\bhttp 502\b|\bhttp 504\b|"
    r"bad gateway|gateway timeout|internal error|internal \(code 500\)|server error|"
    r"disconnect|网络|超时|连接中断|断开",
    re.IGNORECASE,
)


def strip_status_badges(title: str, config: dict[str, Any] | None = None) -> str:
    """Strip leading/trailing running, interruption, task, and legacy context badges."""
    if not title:
        return ""

    leading = ["🟢 ", "🟡 ", "🔵 ", "🟢", "🟡", "🔵"]
    trailing = [" 🟡", "🟡", " 🟢", "🟢", " 🔵", "🔵"]

    if config:
        rp = config.get("running_prefix") or ""
        rp_clean = rp.strip()
        for item in (rp, rp_clean):
            if item and item not in leading:
                leading.insert(0, item)
        if rp_clean:
            for item in (f" {rp_clean}", rp_clean):
                if item not in trailing:
                    trailing.insert(0, item)

        for key in ("interrupted_symbol", "task_symbol"):
            sym = (config.get(key) or "").strip()
            if sym:
                for item in (f"{sym} ", sym):
                    if item not in leading:
                        leading.insert(0, item)
                for item in (f" {sym}", sym):
                    if item not in trailing:
                        trailing.insert(0, item)

    result = title
    changed = True
    while changed:
        changed = False
        for pref in leading:
            if pref and result.startswith(pref):
                result = result[len(pref) :]
                changed = True
                break
        next_res = _CTX_PREFIX_RE.sub("", result)
        if next_res != result:
            result = next_res
            changed = True
        for suf in trailing:
            if suf and result.endswith(suf):
                result = result[: -len(suf)]
                changed = True
                break
        next_res = _CTX_SUFFIX_RE.sub("", result)
        if next_res != result:
            result = next_res
            changed = True
    return result.strip()


def compose_title(
    clean_title: str,
    run_state: str,
    is_interrupted: bool,
    cfg: dict[str, Any],
    has_bg_task: bool = False,
) -> str:
    """Compose the desired sidebar title based on running, interrupted, and background task state."""
    task_sym = ""
    if has_bg_task and cfg.get("task_badge", True):
        task_sym = (cfg.get("task_symbol") or "🔵").strip() or "🔵"

    if run_state in RUNNING_STATES:
        if cfg.get("title_badge", True):
            if not task_sym:
                return f"{cfg.get('running_prefix', '🟢 ')}{clean_title}"
            run_sym = (cfg.get("running_prefix") or "🟢 ").strip() or "🟢"
            return f"{run_sym}{task_sym} {clean_title}"
        return f"{task_sym} {clean_title}" if task_sym else clean_title

    left_parts: list[str] = []
    right_part = ""
    if run_state in ("RUN_STATE_IDLE", "") and is_interrupted and cfg.get("interrupted_badge", True):
        sym = (cfg.get("interrupted_symbol") or "🟡").strip() or "🟡"
        if cfg.get("interrupted_badge_pos", "left") == "right":
            right_part = sym
        else:
            left_parts.append(sym)
    if task_sym:
        left_parts.append(task_sym)

    out = f"{''.join(left_parts)} {clean_title}" if left_parts else clean_title
    if right_part:
        out = f"{out} {right_part}"
    return out


def truncate_summary(summary: str, max_len: int = 36) -> str:
    """Collapse whitespace and truncate summary text to max_len characters."""
    text = " ".join((summary or "").split())
    if len(text) <= max_len:
        return text
    return text[: max_len - 1] + "…"


def parse_iso_ts(iso_str: str) -> float:
    """Parse an RFC 3339 timestamp string (including nanosecond precision) to Unix seconds."""
    if not iso_str:
        return 0.0
    try:
        normalized = iso_str.replace("Z", "+00:00")
        normalized = re.sub(r"\.(\d{6})\d+", r".\1", normalized)
        return datetime.fromisoformat(normalized).timestamp()
    except ValueError:
        return 0.0


def classify_interruption(error_text: str, termination_reason: str = "") -> tuple[str | None, str]:
    """Classify an interruption into ('quota' | 'network' | 'quota_or_network', detail)."""
    term = (termination_reason or "").strip().upper()
    err = " ".join((error_text or "").split())

    if term == "USER_CANCELED":
        return None, ""
    if term == "MAX_TOKEN_BUDGET_EXCEEDED":
        return "quota", truncate_summary(err or "达到 Token 额度上限", 120)
    if err and _NON_INTERRUPT_RE.search(err):
        return None, ""
    if err and _QUOTA_RE.search(err):
        return "quota", truncate_summary(err, 120)
    if err and _NETWORK_RE.search(err):
        return "network", truncate_summary(err, 120)
    if term == "ERROR":
        return "quota_or_network", truncate_summary(err or "任务因异常中断", 120)
    return None, ""


def _read_transcript_tail_steps(
    cid: str,
    app_data_roots: Sequence[str] | None = None,
    max_bytes: int = 24576,
    max_steps: int = 8,
) -> tuple[list[dict[str, Any]], float]:
    """Read only the last few JSONL steps from the conversation transcript."""
    roots = app_data_roots if app_data_roots is not None else APP_DATA_ROOTS
    for root in roots:
        path = os.path.join(root, "brain", cid, ".system_generated", "logs", "transcript.jsonl")
        if not os.path.exists(path):
            continue
        try:
            st = os.stat(path)
        except OSError:
            continue

        cached = _TAIL_CACHE.get(path)
        if cached and cached[0] == st.st_mtime and cached[1] == st.st_size:
            return cached[2], st.st_mtime

        steps: list[dict[str, Any]] = []
        try:
            with open(path, "rb") as fp:
                if st.st_size > max_bytes:
                    fp.seek(st.st_size - max_bytes)
                    fp.readline()  # discard partial first line
                chunk = fp.read().decode("utf-8", errors="ignore")
            for raw_line in chunk.splitlines():
                line = raw_line.strip()
                if not line:
                    continue
                try:
                    obj = json.loads(line)
                    if isinstance(obj, dict):
                        steps.append(obj)
                except ValueError:
                    continue
            if len(steps) > max_steps:
                steps = steps[-max_steps:]
            _TAIL_CACHE[path] = (st.st_mtime, st.st_size, steps)
            return steps, st.st_mtime
        except OSError:
            return [], st.st_mtime
    return [], 0.0


def _extract_tool_names(step: dict[str, Any]) -> list[str]:
    names: list[str] = []
    for tc in step.get("tool_calls") or []:
        if isinstance(tc, dict):
            name = tc.get("name") or (tc.get("tool") or {}).get("name") or ""
            if name:
                names.append(name)
    return names


def inspect_tail_interruption(
    cid: str,
    app_data_roots: Sequence[str] | None = None,
) -> dict[str, Any] | None:
    """Inspect the tail of transcript.jsonl to detect explicit or incomplete interruptions."""
    steps, mtime = _read_transcript_tail_steps(cid, app_data_roots=app_data_roots)
    if not steps:
        return None

    meaningful = [s for s in steps if s.get("type") not in ("SYSTEM_MESSAGE", "CHECKPOINT")]
    if not meaningful:
        return None

    last = meaningful[-1]
    last_type = last.get("type") or ""
    last_status = last.get("status") or ""
    sig = f"{last.get('step_index', -1)}:{last.get('created_at') or int(mtime)}"
    step_ts = parse_iso_ts(last.get("created_at") or "") or mtime

    if last_type == "ERROR_MESSAGE" or (last_type == "PLANNER_RESPONSE" and last_status == "ERROR"):
        err_text = str(last.get("error") or last.get("content") or "").strip()
        reason, detail = classify_interruption(err_text)
        if reason:
            return {
                "kind": "explicit",
                "reason": reason,
                "detail": detail,
                "sig": sig,
                "ts": step_ts,
            }
        return None

    incomplete = False
    if last_type == "USER_INPUT" or last_status == "RUNNING":
        incomplete = True
    elif last_type == "PLANNER_RESPONSE":
        tool_names = _extract_tool_names(last)
        if tool_names and not any(t in INTERACTIVE_OR_TERMINAL_TOOLS for t in tool_names):
            incomplete = True
    elif last_type == "GENERIC":
        for prev in reversed(meaningful[:-1]):
            if prev.get("type") == "PLANNER_RESPONSE":
                tool_names = _extract_tool_names(prev)
                if tool_names and not any(t in INTERACTIVE_OR_TERMINAL_TOOLS for t in tool_names):
                    incomplete = True
                break

    if incomplete:
        return {
            "kind": "incomplete",
            "reason": "quota_or_network",
            "detail": "任务未正常结束（疑似额度耗尽或网络中断）",
            "sig": sig,
            "ts": step_ts,
        }
    return None


def _extract_lexical_text(node: Any, parts: list[str]) -> bool:
    """Collect text from a Lexical AST node and return True if non-empty non-text nodes exist."""
    if not isinstance(node, dict):
        return False
    node_type = node.get("type") or ""
    if node_type == "text":
        text = node.get("text")
        if isinstance(text, str) and text.strip():
            parts.append(text)
        return False
    has_rich = node_type not in ("root", "paragraph", "linebreak", "")
    children = node.get("children")
    if isinstance(children, list):
        for child in children:
            if _extract_lexical_text(child, parts):
                has_rich = True
    return has_rich


def _draft_preview(draft: Any) -> str | None:
    """Return a concise detail string if a conversation-input-drafts entry is non-empty."""
    if not isinstance(draft, dict):
        return None
    media = draft.get("media")
    has_media = isinstance(media, list) and len(media) > 0
    parts: list[str] = []
    editor_json = draft.get("editorStateJson")
    has_rich = False
    if isinstance(editor_json, dict) and isinstance(editor_json.get("root"), dict):
        has_rich = _extract_lexical_text(editor_json["root"], parts)
    text_preview = truncate_summary(" ".join(parts), 60)
    if text_preview:
        return f"输入框草稿：{text_preview}"
    if has_media or has_rich:
        return "输入框中有未发送内容"
    return None


def read_persisted_input_drafts(app_storage_paths: Sequence[str] | None = None) -> dict[str, str]:
    """Read non-empty persisted input drafts from Antigravity's app_storage.json."""
    paths = app_storage_paths if app_storage_paths is not None else APP_STORAGE_PATHS
    drafts_by_cid: dict[str, str] = {}
    for path in paths:
        if not path or not os.path.exists(path):
            continue
        try:
            st = os.stat(path)
        except OSError:
            continue

        cached = _DRAFTS_CACHE.get(path)
        if cached and cached[0] == st.st_mtime and cached[1] == st.st_size:
            for k, v in cached[2].items():
                drafts_by_cid.setdefault(k, v)
            continue

        parsed_map: dict[str, str] = {}
        try:
            with open(path, "r", encoding="utf-8", errors="ignore") as fp:
                storage = json.load(fp)
            raw_drafts = storage.get("conversation-input-drafts") if isinstance(storage, dict) else None
            if isinstance(raw_drafts, str) and raw_drafts.strip():
                raw_drafts = json.loads(raw_drafts)
            if isinstance(raw_drafts, dict):
                for cid, entry in raw_drafts.items():
                    if not isinstance(cid, str) or not cid or cid == "__home__" or cid.startswith("sideQuestionView"):
                        continue
                    preview = _draft_preview(entry)
                    if preview:
                        parsed_map[cid] = preview
        except (OSError, ValueError):
            parsed_map = {}

        _DRAFTS_CACHE[path] = (st.st_mtime, st.st_size, parsed_map)
        for k, v in parsed_map.items():
            drafts_by_cid.setdefault(k, v)
    return drafts_by_cid
