"""State reconciliation engine, snapshot builder, and lifecycle hook handler."""

from __future__ import annotations

import json
import os
import sys
import time
import urllib.error
from datetime import datetime, timezone
from typing import Any

from .classifier import (
    classify_interruption,
    compose_title,
    inspect_tail_interruption,
    parse_iso_ts,
    read_persisted_input_drafts,
    strip_status_badges,
    truncate_summary,
)
from .config import (
    ACTIVE_STATES,
    CANCELLING_STATES,
    PENDING_SETTLE_SEC,
    RECENT_TAIL_WINDOW_SEC,
    RUNNING_STATES,
    STATE_TTL_SEC,
    STOP_GRACE_SEC,
    get_data_dir,
    load_state,
    log_msg,
    save_state,
    state_lock,
)
from .rpc import (
    extract_queued_user_messages,
    find_language_server_info,
    is_child_conversation,
    list_all_conversations,
    list_background_tasks,
    list_cascade_trajectories,
    rpc_conversation,
    stream_agent_state_snapshot,
)
from .translator import needs_translation, translate_clean_titles

LIVE_PENDING_REASONS = frozenset({"queued", "draft"})


def _prune_ttl_map(mapping: dict[str, Any], now: float, predicate: Any) -> dict[str, Any]:
    return {k: v for k, v in mapping.items() if isinstance(v, (int, float)) and predicate(v, now)}


def _record_interrupted(
    interrupted: dict[str, Any],
    dismissed: dict[str, str],
    cid: str,
    reason: str,
    detail: str,
    ts: float,
    sig: str,
) -> None:
    interrupted[cid] = {
        "reason": reason,
        "detail": detail,
        "at": datetime.fromtimestamp(ts, timezone.utc).isoformat(),
        "sig": sig,
    }
    if dismissed.get(cid) == sig:
        dismissed.pop(cid, None)


def _clear_tracking_for_cid(state: dict[str, Any], managed_pins: set[str], cid: str) -> None:
    managed_pins.discard(cid)
    state["pin_watch"].pop(cid, None)
    state["managed_titles"].pop(cid, None)
    state["active_runs"].pop(cid, None)
    state["interrupted"].pop(cid, None)
    state["pending_interrupt_check"].pop(cid, None)
    state["clean_stop"].pop(cid, None)
    state["user_canceled"].pop(cid, None)


def _extract_traj_metrics(conv: dict[str, Any], traj: dict[str, Any] | None) -> tuple[float, float, int]:
    """Return (last_view_ts, last_input_ts, last_input_step) for a conversation."""
    t = traj if isinstance(traj, dict) else {}
    c_ann = conv.get("annotations") or {}
    t_ann = t.get("annotations") or {}
    view_ts = max(
        parse_iso_ts(c_ann.get("lastUserViewTime") or ""),
        parse_iso_ts(t_ann.get("lastUserViewTime") or ""),
    )
    input_ts = parse_iso_ts(t.get("lastUserInputTime") or "")
    raw_idx = t.get("lastUserInputStepIndex")
    last_input_step = int(raw_idx) if isinstance(raw_idx, (int, float)) else -1
    return view_ts, input_ts, last_input_step


def _collect_view_times(
    trajectories: dict[str, dict[str, Any]] | None,
    by_id: dict[str, dict[str, Any]],
) -> dict[str, float]:
    """Collect lastUserViewTime across all known top-level conversations."""
    views: dict[str, float] = {}
    if isinstance(trajectories, dict):
        for t_cid, t_info in trajectories.items():
            t_meta = t_info.get("trajectoryMetadata") or {}
            root_id = t_meta.get("rootConversationId") or ""
            if t_meta.get("parentConversationId") or (root_id and root_id != t_cid):
                continue
            vt = parse_iso_ts(((t_info.get("annotations") or {}).get("lastUserViewTime")) or "")
            if vt > 0:
                views[t_cid] = vt
    for c_cid, conv in by_id.items():
        if is_child_conversation(conv):
            continue
        vt = parse_iso_ts(((conv.get("annotations") or {}).get("lastUserViewTime")) or "")
        if vt > views.get(c_cid, 0.0):
            views[c_cid] = vt
    return views


def _max_other_view_ts(views: dict[str, float], target_cid: str) -> float:
    return max((v for k, v in views.items() if k != target_cid), default=0.0)


def _record_running_pin_watch(
    pin_watch: dict[str, Any],
    cid: str,
    now: float,
    input_ts: float,
    last_input_step: int,
) -> None:
    prev = pin_watch.get(cid)
    started_ts = prev.get("run_started_ts", now) if isinstance(prev, dict) and prev.get("phase") == "running" else now
    prev_in = float(prev.get("input_ts") or 0.0) if isinstance(prev, dict) else 0.0
    prev_step = int(prev.get("last_input_step", -1)) if isinstance(prev, dict) else -1
    pin_watch[cid] = {
        "phase": "running",
        "run_started_ts": started_ts,
        "view_at_stop": 0.0,
        "clicked_view_ts": 0.0,
        "input_ts": max(prev_in, input_ts),
        "last_input_step": max(prev_step, last_input_step),
    }


def _reset_idle_pin_watch(
    view_ts: float,
    other_max_view_ts: float,
    has_queued: bool,
    input_ts: float,
    last_input_step: int,
) -> dict[str, Any]:
    if has_queued:
        phase = "queued_wait"
        clicked_ts = 0.0
    elif view_ts > 0.0 and view_ts > other_max_view_ts + 1e-6:
        phase = "viewing"
        clicked_ts = view_ts
    else:
        phase = "awaiting_click"
        clicked_ts = 0.0
    return {
        "phase": phase,
        "view_at_stop": view_ts,
        "clicked_view_ts": clicked_ts,
        "input_ts": input_ts,
        "last_input_step": last_input_step,
    }


def _reconcile_idle_managed_pin(
    cid: str,
    cur_pinned: bool,
    has_queued: bool,
    can_unpin_check: bool,
    view_ts: float,
    other_max_view_ts: float,
    input_ts: float,
    last_input_step: int,
    trajectories_ok: bool,
    cfg: dict[str, Any],
    managed_pins: set[str],
    pin_watch: dict[str, Any],
    patch: dict[str, Any],
) -> None:
    """Keep auto-pinned chats pinned until clicked, switched away, and with no follow-up prompt."""
    if cid not in managed_pins:
        pin_watch.pop(cid, None)
        return

    if not cur_pinned:
        managed_pins.discard(cid)
        pin_watch.pop(cid, None)
        return

    if not cfg.get("auto_pin", True) or not cfg.get("unpin_after_view", True):
        patch["pinned"] = False
        managed_pins.discard(cid)
        pin_watch.pop(cid, None)
        return

    if not trajectories_ok:
        return

    entry = pin_watch.get(cid)
    if not isinstance(entry, dict) or entry.get("phase") == "running":
        prev_in = float(entry.get("input_ts") or 0.0) if isinstance(entry, dict) else 0.0
        prev_step = int(entry.get("last_input_step", -1)) if isinstance(entry, dict) else -1
        pin_watch[cid] = _reset_idle_pin_watch(
            view_ts,
            other_max_view_ts,
            has_queued,
            max(prev_in, input_ts),
            max(prev_step, last_input_step),
        )
        return

    prev_in = float(entry.get("input_ts") or 0.0)
    prev_step = int(entry.get("last_input_step", -1))
    input_bumped = (input_ts > prev_in + 1e-6) or (
        last_input_step >= 0 and prev_step >= 0 and last_input_step > prev_step
    )
    was_queued = entry.get("phase") == "queued_wait"

    if has_queued or input_bumped or was_queued:
        pin_watch[cid] = _reset_idle_pin_watch(
            view_ts,
            other_max_view_ts,
            has_queued,
            max(prev_in, input_ts),
            max(prev_step, last_input_step),
        )
        return

    if entry.get("phase") == "awaiting_click" and view_ts > float(entry.get("view_at_stop") or 0.0) + 1e-6:
        entry["phase"] = "viewing"
        entry["clicked_view_ts"] = view_ts
        entry["view_at_stop"] = view_ts

    if (
        can_unpin_check
        and entry.get("phase") == "viewing"
        and other_max_view_ts > float(entry.get("clicked_view_ts") or 0.0) + 1e-6
    ):
        patch["pinned"] = False
        managed_pins.discard(cid)
        pin_watch.pop(cid, None)


def _apply_stop_hint(
    state: dict[str, Any],
    cid: str,
    now: float,
    stop_info: dict[str, str] | None,
) -> None:
    state["stop_grace"][cid] = now + STOP_GRACE_SEC
    state["pending_interrupt_check"].pop(cid, None)
    if stop_info is None:
        return

    term_reason = (stop_info.get("termination_reason") or "").strip().upper()
    err_msg = (stop_info.get("error") or "").strip()
    interrupted = state["interrupted"]

    if term_reason == "USER_CANCELED":
        state["user_canceled"][cid] = now
        interrupted.pop(cid, None)
        return

    reason, detail = classify_interruption(err_msg, term_reason)
    tail = inspect_tail_interruption(cid)
    if not reason and (term_reason == "ERROR" or err_msg) and tail and tail.get("kind") == "explicit":
        reason = tail["reason"]
        detail = tail["detail"]

    if reason:
        sig = (tail or {}).get("sig") or f"stop:{int(now)}"
        _record_interrupted(interrupted, state["dismissed_interruptions"], cid, reason, detail, now, sig)
    else:
        state["clean_stop"][cid] = now
        interrupted.pop(cid, None)


def _reconcile_title_patch(
    cid: str,
    cur_title: str,
    summary: str,
    run_state: str,
    is_interrupted: bool,
    has_bg_task: bool,
    cfg: dict[str, Any],
    managed_titles: dict[str, Any],
    translated_title: str | None = None,
) -> str | None:
    clean_title = strip_status_badges(cur_title, cfg)
    raw_base = clean_title or truncate_summary(summary)
    if not raw_base:
        return None

    tr_clean = (translated_title or "").strip()
    base_title = tr_clean or raw_base

    desired_title = compose_title(base_title, run_state, is_interrupted, cfg, has_bg_task=has_bg_task)
    if desired_title != base_title:
        existing_meta = managed_titles.get(cid)
        if not existing_meta:
            managed_titles[cid] = {
                "had_custom_title": True,
                "badged_title_written": desired_title,
            }
        else:
            existing_meta["had_custom_title"] = True
            existing_meta["badged_title_written"] = desired_title
        return desired_title if cur_title != desired_title else None

    managed_titles.pop(cid, None)
    if base_title and cur_title != base_title:
        return base_title
    return None


def sync_all(
    data_dir: str | None = None,
    hint_cid: str | None = None,
    hint_mode: str | None = None,
    fast_only: bool = False,
    stop_info: dict[str, str] | None = None,
) -> dict[str, Any]:
    """Reconcile sidebar pin state, running 🟢 badge, and interrupted 🟡 badge."""
    resolved_dir = get_data_dir(data_dir)
    addr, csrf = find_language_server_info(data_dir=resolved_dir)
    if not addr or not csrf:
        return {"ok": False, "error": "Language Server 未运行", "changes": 0}

    with state_lock(resolved_dir):
        state = load_state(resolved_dir)
        cfg = state["config"]
        now = time.time()

        state["stop_grace"] = _prune_ttl_map(state["stop_grace"], now, lambda v, t: v > t)
        state["clean_stop"] = _prune_ttl_map(state["clean_stop"], now, lambda v, t: (t - v) < STATE_TTL_SEC)
        state["user_canceled"] = _prune_ttl_map(state["user_canceled"], now, lambda v, t: (t - v) < STATE_TTL_SEC)
        state["pending_interrupt_check"] = _prune_ttl_map(
            state["pending_interrupt_check"], now, lambda v, t: (t - v) < STATE_TTL_SEC
        )

        managed_pins = set(state["managed_pins"])
        pin_watch = state["pin_watch"]
        managed_titles = state["managed_titles"]
        active_runs = state["active_runs"]
        stop_grace = state["stop_grace"]
        interrupted = state["interrupted"]
        dismissed = state["dismissed_interruptions"]
        clean_stop = state["clean_stop"]
        user_canceled = state["user_canceled"]
        pending_check = state["pending_interrupt_check"]

        if hint_cid:
            if hint_mode == "running":
                stop_grace.pop(hint_cid, None)
                interrupted.pop(hint_cid, None)
                pending_check.pop(hint_cid, None)
                clean_stop.pop(hint_cid, None)
                user_canceled.pop(hint_cid, None)
            elif hint_mode == "stopping":
                _apply_stop_hint(state, hint_cid, now, stop_info)

        by_id: dict[str, dict[str, Any]] = {}
        if not fast_only:
            convs = list_all_conversations(addr, csrf, page_size=50, max_pages=1)
            by_id = {c["id"]: c for c in convs if c.get("id")}

        bg_tasks_by_cid = list_background_tasks(addr, csrf)
        trajectories = list_cascade_trajectories(addr, csrf)

        tracked_ids = (
            managed_pins
            | set(pin_watch.keys())
            | set(managed_titles.keys())
            | set(active_runs.keys())
            | set(interrupted.keys())
            | set(pending_check.keys())
            | set(bg_tasks_by_cid.keys())
        )
        if hint_cid:
            tracked_ids.add(hint_cid)

        for tid in tracked_ids:
            if tid not in by_id:
                try:
                    conv = rpc_conversation("GetConversation", {"conversationId": tid}, addr, csrf)
                    if conv and conv.get("id"):
                        by_id[tid] = conv
                except urllib.error.HTTPError as err:
                    if err.code in (400, 404):
                        _clear_tracking_for_cid(state, managed_pins, tid)
                except Exception:
                    pass

        persisted_drafts = read_persisted_input_drafts()
        view_ts_by_cid = _collect_view_times(trajectories, by_id)
        trajectories_ok = (trajectories is not None) or bool(view_ts_by_cid)

        translations: dict[str, str] = {}
        if cfg.get("auto_translate", True):
            candidates: list[str] = []
            for conv in by_id.values():
                if is_child_conversation(conv):
                    continue
                c_ann = conv.get("annotations") or {}
                c_st = conv.get("state") or {}
                raw_base = strip_status_badges(c_ann.get("title") or "", cfg) or truncate_summary(
                    c_st.get("summary") or ""
                )
                if raw_base and needs_translation(raw_base):
                    candidates.append(raw_base)
            if candidates:
                translations = translate_clean_titles(
                    candidates,
                    resolved_dir,
                    allow_network=(not fast_only),
                )

        changes = 0
        for cid, conv in by_id.items():
            annotations = conv.get("annotations") or {}
            conv_state = conv.get("state") or {}
            cur_pinned = bool(annotations.get("pinned", False))
            cur_title = annotations.get("title") or ""

            if is_child_conversation(conv):
                had_pin = cid in managed_pins and cur_pinned
                _clear_tracking_for_cid(state, managed_pins, cid)
                patch: dict[str, Any] = {}
                if had_pin:
                    patch["pinned"] = False
                clean = strip_status_badges(cur_title, cfg)
                if cur_title != clean and clean:
                    patch["title"] = clean
                if patch:
                    try:
                        rpc_conversation("UpdateConversation", {"conversationId": cid, "annotations": patch}, addr, csrf)
                        changes += 1
                    except Exception:
                        pass
                continue

            view_ts, input_ts, last_input_step = _extract_traj_metrics(
                conv, trajectories.get(cid) if isinstance(trajectories, dict) else None
            )
            other_max_view_ts = _max_other_view_ts(view_ts_by_cid, cid)

            run_state = conv_state.get("runState") or "RUN_STATE_IDLE"
            if cid == hint_cid:
                if hint_mode == "running" and run_state == "RUN_STATE_IDLE":
                    run_state = "RUN_STATE_RUNNING"
                elif hint_mode == "stopping":
                    run_state = "RUN_STATE_IDLE"
            elif cid in stop_grace and run_state in ACTIVE_STATES:
                pw = pin_watch.get(cid) or {}
                pw_in = float(pw.get("input_ts") or 0.0)
                if pw_in > 0 and input_ts > pw_in + 1e-6:
                    stop_grace.pop(cid, None)
                else:
                    run_state = "RUN_STATE_IDLE"

            patch = {}
            if run_state in RUNNING_STATES:
                was_active = cid in active_runs
                interrupted.pop(cid, None)
                pending_check.pop(cid, None)
                clean_stop.pop(cid, None)
                user_canceled.pop(cid, None)

                if cfg.get("auto_pin", True):
                    if not cur_pinned:
                        if (was_active or cid in pin_watch) and cid in managed_pins:
                            managed_pins.discard(cid)
                            pin_watch.pop(cid, None)
                        else:
                            patch["pinned"] = True
                            managed_pins.add(cid)
                    if cid in managed_pins:
                        _record_running_pin_watch(pin_watch, cid, now, input_ts, last_input_step)
                else:
                    if cid in managed_pins and cur_pinned:
                        patch["pinned"] = False
                    managed_pins.discard(cid)
                    pin_watch.pop(cid, None)

                active_runs[cid] = run_state

            elif run_state in CANCELLING_STATES:
                user_canceled[cid] = now
                interrupted.pop(cid, None)
                pending_check.pop(cid, None)
                active_runs[cid] = run_state
                if cid in managed_pins and not cur_pinned:
                    managed_pins.discard(cid)
                    pin_watch.pop(cid, None)

            else:
                prev_run_state = active_runs.pop(cid, None)
                can_check_live = not fast_only or cid == hint_cid

                if prev_run_state in CANCELLING_STATES:
                    user_canceled[cid] = now
                    interrupted.pop(cid, None)
                    pending_check.pop(cid, None)
                elif cid in user_canceled or cid in clean_stop:
                    pending_check.pop(cid, None)
                elif (
                    (cid not in interrupted or (interrupted.get(cid) or {}).get("reason") in LIVE_PENDING_REASONS)
                    and can_check_live
                ):
                    tail = inspect_tail_interruption(cid)
                    if tail and tail["kind"] == "explicit":
                        is_recent = (
                            (prev_run_state in RUNNING_STATES)
                            or (cid in pending_check)
                            or ((now - tail["ts"]) < RECENT_TAIL_WINDOW_SEC)
                        )
                        if is_recent and dismissed.get(cid) != tail["sig"]:
                            _record_interrupted(
                                interrupted,
                                dismissed,
                                cid,
                                tail["reason"],
                                tail["detail"],
                                tail["ts"],
                                tail["sig"],
                            )
                            pending_check.pop(cid, None)
                    elif prev_run_state in RUNNING_STATES:
                        pending_check[cid] = now
                    elif cid in pending_check and (now - pending_check[cid]) >= PENDING_SETTLE_SEC:
                        pending_check.pop(cid, None)
                        if tail and tail["kind"] in ("explicit", "incomplete") and dismissed.get(cid) != tail["sig"]:
                            _record_interrupted(
                                interrupted,
                                dismissed,
                                cid,
                                tail["reason"],
                                tail["detail"],
                                now,
                                tail["sig"],
                            )

                # Reconcile live queued messages / persisted drafts and managed-pin release rules
                existing_reason = (interrupted.get(cid) or {}).get("reason")
                has_queued_live = existing_reason == "queued"
                need_stream_check = can_check_live and (
                    existing_reason is None or existing_reason in LIVE_PENDING_REASONS or cid in managed_pins
                )
                if need_stream_check:
                    agent_upd = stream_agent_state_snapshot(cid, addr, csrf)
                    queued_msgs = extract_queued_user_messages(agent_upd)
                    has_queued_live = bool(queued_msgs)
                    if existing_reason is None or existing_reason in LIVE_PENDING_REASONS:
                        draft_detail = persisted_drafts.get(cid)
                        if queued_msgs:
                            msg_ids = ",".join(str(m.get("id") or "") for m in queued_msgs)
                            q_sig = f"queued:{msg_ids or len(queued_msgs)}"
                            if dismissed.get(cid) != q_sig:
                                _record_interrupted(
                                    interrupted,
                                    dismissed,
                                    cid,
                                    "queued",
                                    f"队列中有 {len(queued_msgs)} 条待发送消息",
                                    now,
                                    q_sig,
                                )
                            elif existing_reason in LIVE_PENDING_REASONS:
                                interrupted.pop(cid, None)
                        elif draft_detail:
                            d_sig = f"draft:{draft_detail}"
                            if dismissed.get(cid) != d_sig:
                                _record_interrupted(
                                    interrupted,
                                    dismissed,
                                    cid,
                                    "draft",
                                    draft_detail,
                                    now,
                                    d_sig,
                                )
                            elif existing_reason in LIVE_PENDING_REASONS:
                                interrupted.pop(cid, None)
                        elif existing_reason in LIVE_PENDING_REASONS:
                            interrupted.pop(cid, None)
                        if not queued_msgs and str(dismissed.get(cid) or "").startswith("queued:"):
                            dismissed.pop(cid, None)
                        if not draft_detail and str(dismissed.get(cid) or "").startswith("draft:"):
                            dismissed.pop(cid, None)

                _reconcile_idle_managed_pin(
                    cid=cid,
                    cur_pinned=cur_pinned,
                    has_queued=has_queued_live,
                    can_unpin_check=can_check_live,
                    view_ts=view_ts,
                    other_max_view_ts=other_max_view_ts,
                    input_ts=input_ts,
                    last_input_step=last_input_step,
                    trajectories_ok=trajectories_ok,
                    cfg=cfg,
                    managed_pins=managed_pins,
                    pin_watch=pin_watch,
                    patch=patch,
                )

            is_interrupted = cid in interrupted
            has_bg_task = bool(bg_tasks_by_cid.get(cid))
            raw_base_for_tr = strip_status_badges(cur_title, cfg) or truncate_summary(conv_state.get("summary") or "")
            new_title = _reconcile_title_patch(
                cid,
                cur_title,
                conv_state.get("summary") or "",
                run_state,
                is_interrupted,
                has_bg_task,
                cfg,
                managed_titles,
                translated_title=translations.get(raw_base_for_tr),
            )
            if new_title is not None:
                patch["title"] = new_title

            if patch:
                try:
                    rpc_conversation("UpdateConversation", {"conversationId": cid, "annotations": patch}, addr, csrf)
                    changes += 1
                    log_msg(
                        resolved_dir,
                        f"Updated {cid[:8]} ({run_state}, interrupted={is_interrupted}, task={has_bg_task}): {patch}",
                    )
                except Exception as exc:
                    log_msg(resolved_dir, f"Failed UpdateConversation {cid[:8]}: {exc}")

        for stale_cid in [k for k in pin_watch if k not in managed_pins]:
            pin_watch.pop(stale_cid, None)
        state["managed_pins"] = sorted(managed_pins)
        state["last_sync_at"] = datetime.now(timezone.utc).isoformat()
        save_state(resolved_dir, state)
        return {"ok": True, "changes": changes, "total": len(by_id)}


def get_snapshot(data_dir: str | None = None) -> dict[str, Any]:
    """Return a UI-ready snapshot of conversation run states, interruptions, and pins."""
    resolved_dir = get_data_dir(data_dir)
    addr, csrf = find_language_server_info(data_dir=resolved_dir)
    state = load_state(resolved_dir)
    cfg = state["config"]

    if not addr or not csrf:
        return {
            "connected": False,
            "error": "未检测到运行中的 Antigravity Language Server",
            "config": cfg,
            "conversations": [],
            "counts": {"running": 0, "interrupted": 0, "tasks": 0, "idle": 0, "pinned": 0, "managedPins": 0},
            "lastSyncAt": state.get("last_sync_at"),
        }

    convs = list_all_conversations(addr, csrf, page_size=50, max_pages=1)
    bg_tasks_by_cid = list_background_tasks(addr, csrf)
    managed_pins = set(state["managed_pins"])
    pin_watch = state.get("pin_watch") or {}
    interrupted_map = state.get("interrupted") or {}
    rows: list[dict[str, Any]] = []
    counts = {
        "running": 0,
        "interrupted": 0,
        "tasks": 0,
        "idle": 0,
        "pinned": 0,
        "managedPins": len(managed_pins),
    }

    for conv in convs:
        cid = conv.get("id", "")
        ann = conv.get("annotations") or {}
        st = conv.get("state") or {}
        meta = conv.get("metadata") or {}
        run_state = st.get("runState") or "RUN_STATE_IDLE"
        pinned = bool(ann.get("pinned", False))
        raw_title = ann.get("title") or ""
        display_title = (
            strip_status_badges(raw_title, cfg)
            or truncate_summary(st.get("summary") or "", 64)
            or f"对话 {cid[:8]}"
        )

        intr = interrupted_map.get(cid) if run_state not in RUNNING_STATES else None
        is_interrupted = bool(intr)
        tasks = bg_tasks_by_cid.get(cid) or []
        has_bg_task = bool(tasks)

        if has_bg_task:
            counts["tasks"] += 1

        if run_state in RUNNING_STATES:
            counts["running"] += 1
            rank = 0
        elif is_interrupted:
            counts["interrupted"] += 1
            rank = 1
        elif has_bg_task:
            rank = 2
        else:
            counts["idle"] += 1
            rank = 3 if pinned else 4

        if pinned:
            counts["pinned"] += 1

        rows.append(
            {
                "id": cid,
                "title": display_title,
                "rawTitle": raw_title,
                "summary": st.get("summary") or "",
                "runState": run_state,
                "interrupted": is_interrupted,
                "interruptedReason": (intr or {}).get("reason", ""),
                "interruptedDetail": (intr or {}).get("detail", ""),
                "interruptedAt": (intr or {}).get("at", ""),
                "hasBackgroundTask": has_bg_task,
                "backgroundTasks": tasks,
                "pinned": pinned,
                "managedPin": cid in managed_pins,
                "pinHoldPhase": (pin_watch.get(cid) or {}).get("phase", "") if cid in managed_pins else "",
                "starred": bool(ann.get("starred", False)),
                "tags": ann.get("tags") or [],
                "updateTime": st.get("updateTime") or meta.get("createTime") or "",
                "projectId": meta.get("projectId") or "",
                "_rank": rank,
            }
        )

    rows.sort(key=lambda r: (r["_rank"], -parse_iso_ts(r["updateTime"])))
    for row in rows:
        row.pop("_rank", None)

    return {
        "connected": True,
        "config": cfg,
        "conversations": rows,
        "counts": counts,
        "lastSyncAt": state.get("last_sync_at"),
    }


def set_manual_pin(data_dir: str | None, cid: str, pinned: bool) -> dict[str, Any]:
    """Manually pin or unpin a conversation so auto-unpin will not override it."""
    resolved_dir = get_data_dir(data_dir)
    addr, csrf = find_language_server_info(data_dir=resolved_dir)
    if not addr or not csrf:
        raise RuntimeError("Language Server 未连接")

    with state_lock(resolved_dir):
        state = load_state(resolved_dir)
        managed_pins = set(state["managed_pins"])
        managed_pins.discard(cid)
        state["managed_pins"] = sorted(managed_pins)
        state["pin_watch"].pop(cid, None)
        save_state(resolved_dir, state)

    return rpc_conversation(
        "UpdateConversation",
        {"conversationId": cid, "annotations": {"pinned": bool(pinned)}},
        addr,
        csrf,
    )


def clear_interrupted(data_dir: str | None, cid: str | None = None) -> dict[str, Any]:
    """Dismiss interruption 🟡 markers for one conversation or all conversations."""
    resolved_dir = get_data_dir(data_dir)
    with state_lock(resolved_dir):
        state = load_state(resolved_dir)
        interrupted = state["interrupted"]
        dismissed = state["dismissed_interruptions"]
        pending = state["pending_interrupt_check"]

        if cid:
            info = interrupted.pop(cid, None)
            if isinstance(info, dict) and info.get("sig"):
                dismissed[cid] = info["sig"]
            pending.pop(cid, None)
        else:
            for item_cid, info in list(interrupted.items()):
                if isinstance(info, dict) and info.get("sig"):
                    dismissed[item_cid] = info["sig"]
            interrupted.clear()
            pending.clear()
        save_state(resolved_dir, state)
    return sync_all(resolved_dir)


def update_config(
    data_dir: str | None,
    auto_pin: bool | None = None,
    unpin_after_view: bool | None = None,
    title_badge: bool | None = None,
    interrupted_badge: bool | None = None,
    interrupted_badge_pos: str | None = None,
    task_badge: bool | None = None,
    auto_translate: bool | None = None,
) -> dict[str, Any]:
    """Persist configuration updates and immediately reconcile sidebar badges."""
    resolved_dir = get_data_dir(data_dir)
    with state_lock(resolved_dir):
        state = load_state(resolved_dir)
        if auto_pin is not None:
            state["config"]["auto_pin"] = bool(auto_pin)
        if unpin_after_view is not None:
            state["config"]["unpin_after_view"] = bool(unpin_after_view)
        if title_badge is not None:
            state["config"]["title_badge"] = bool(title_badge)
        if interrupted_badge is not None:
            state["config"]["interrupted_badge"] = bool(interrupted_badge)
        if interrupted_badge_pos in ("left", "right"):
            state["config"]["interrupted_badge_pos"] = interrupted_badge_pos
        if task_badge is not None:
            state["config"]["task_badge"] = bool(task_badge)
        if auto_translate is not None:
            state["config"]["auto_translate"] = bool(auto_translate)
        save_state(resolved_dir, state)
    sync_all(resolved_dir)
    return load_state(resolved_dir)["config"]


def translate_all_titles(
    data_dir: str | None = None,
    max_pages: int = 4,
) -> dict[str, Any]:
    """Scan conversations and translate English titles to Chinese while preserving status badges."""
    resolved_dir = get_data_dir(data_dir)
    addr, csrf = find_language_server_info(data_dir=resolved_dir)
    if not addr or not csrf:
        return {"ok": False, "error": "Language Server 未连接", "translated": 0, "scanned": 0, "items": []}

    convs = list_all_conversations(addr, csrf, page_size=50, max_pages=max_pages)
    bg_tasks_by_cid = list_background_tasks(addr, csrf)

    with state_lock(resolved_dir):
        state = load_state(resolved_dir)
        cfg = state["config"]
        interrupted = state["interrupted"]
        managed_titles = state["managed_titles"]

        pending: list[tuple[dict[str, Any], str]] = []
        for conv in convs:
            if is_child_conversation(conv):
                continue
            ann = conv.get("annotations") or {}
            st = conv.get("state") or {}
            raw_base = strip_status_badges(ann.get("title") or "", cfg) or truncate_summary(st.get("summary") or "")
            if raw_base and needs_translation(raw_base):
                pending.append((conv, raw_base))

        unique_bases = list(dict.fromkeys(base for _, base in pending))
        translations: dict[str, str] = {}
        chunk_size = 15
        for idx in range(0, len(unique_bases), chunk_size):
            chunk = unique_bases[idx : idx + chunk_size]
            translations.update(
                translate_clean_titles(
                    chunk,
                    resolved_dir,
                    allow_network=True,
                    max_batch=chunk_size,
                )
            )

        items: list[dict[str, str]] = []
        for conv, raw_base in pending:
            zh_title = (translations.get(raw_base) or "").strip()
            if not zh_title or zh_title == raw_base:
                continue
            cid = conv.get("id") or ""
            if not cid:
                continue
            ann = conv.get("annotations") or {}
            st = conv.get("state") or {}
            cur_title = ann.get("title") or ""
            run_state = st.get("runState") or "RUN_STATE_IDLE"
            is_intr = cid in interrupted
            has_bg = bool(bg_tasks_by_cid.get(cid))
            desired = compose_title(zh_title, run_state, is_intr, cfg, has_bg_task=has_bg)
            if desired == cur_title:
                continue
            try:
                rpc_conversation("UpdateConversation", {"conversationId": cid, "annotations": {"title": desired}}, addr, csrf)
                if desired != zh_title:
                    managed_titles[cid] = {
                        "had_custom_title": True,
                        "badged_title_written": desired,
                    }
                else:
                    managed_titles.pop(cid, None)
                items.append({"id": cid, "from": raw_base, "to": zh_title})
                log_msg(resolved_dir, f"Translated {cid[:8]}: {raw_base!r} -> {desired!r}")
            except Exception as exc:
                log_msg(resolved_dir, f"Failed translate UpdateConversation {cid[:8]}: {exc}")

        if items:
            save_state(resolved_dir, state)
        return {"ok": True, "translated": len(items), "scanned": len(convs), "items": items}


def restore_all_managed(data_dir: str | None = None) -> dict[str, Any]:
    """Remove all plugin-managed pins and 🟢/🟡 badges across tracked conversations."""
    resolved_dir = get_data_dir(data_dir)
    addr, csrf = find_language_server_info(data_dir=resolved_dir)
    if not addr or not csrf:
        return {"ok": False, "error": "Language Server 未连接", "restored": 0}

    restored = 0
    with state_lock(resolved_dir):
        state = load_state(resolved_dir)
        cfg = state["config"]
        dismissed = state["dismissed_interruptions"]
        for cid, info in state["interrupted"].items():
            if isinstance(info, dict) and info.get("sig"):
                dismissed[cid] = info["sig"]

        targets = set(state["managed_pins"]) | set(state["managed_titles"].keys()) | set(state["interrupted"].keys())
        for cid in targets:
            try:
                conv = rpc_conversation("GetConversation", {"conversationId": cid}, addr, csrf)
                ann = conv.get("annotations") or {}
                patch: dict[str, Any] = {}
                if cid in state["managed_pins"] and ann.get("pinned"):
                    patch["pinned"] = False
                cur_title = ann.get("title") or ""
                clean = strip_status_badges(cur_title, cfg)
                if cur_title != clean and clean:
                    patch["title"] = clean
                if patch:
                    rpc_conversation("UpdateConversation", {"conversationId": cid, "annotations": patch}, addr, csrf)
                    restored += 1
            except Exception:
                pass
        state["managed_pins"] = []
        state["pin_watch"] = {}
        state["managed_titles"] = {}
        state["active_runs"] = {}
        state["interrupted"] = {}
        state["pending_interrupt_check"] = {}
        save_state(resolved_dir, state)
    return {"ok": True, "restored": restored}


def _is_child_cid(data_dir: str, cid: str) -> bool:
    if not cid:
        return False
    try:
        addr, csrf = find_language_server_info(data_dir=data_dir)
        if addr and csrf:
            conv = rpc_conversation("GetConversation", {"conversationId": cid}, addr, csrf)
            return is_child_conversation(conv)
    except Exception:
        pass
    return False


def _hook_noop_response(hook_event: str) -> dict[str, Any]:
    if hook_event == "Stop":
        return {"decision": "allow"}
    if hook_event == "PreInvocation":
        return {"injectSteps": [], "terminationBehavior": ""}
    return {"injectSteps": []}


def run_hook() -> None:
    """Handle Antigravity lifecycle hook stdin/stdout contract."""
    if hasattr(sys.stdin, "reconfigure"):
        sys.stdin.reconfigure(encoding="utf-8", errors="ignore")
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")

    data_dir = get_data_dir()
    hook_event = ""
    cid = os.environ.get("ANTIGRAVITY_CONVERSATION_ID")
    payload: dict[str, Any] = {}

    try:
        raw = sys.stdin.read()
        if raw.strip():
            payload = json.loads(raw)
            hook_event = payload.get("hookEventName") or ""
            cid = payload.get("conversationId") or cid
    except Exception as exc:
        log_msg(data_dir, f"Hook stdin parse error: {exc}")

    if cid and _is_child_cid(data_dir, cid):
        print(json.dumps(_hook_noop_response(hook_event), ensure_ascii=False))
        sys.stdout.flush()
        return

    hint_mode: str | None = None
    stop_info: dict[str, str] | None = None
    if hook_event in ("SessionStart", "PreInvocation"):
        hint_mode = "running"
    elif hook_event == "Stop":
        hint_mode = "stopping"
        stop_info = {
            "termination_reason": payload.get("terminationReason") or "",
            "error": payload.get("error") or "",
        }
        log_msg(
            data_dir,
            f"Hook Stop {(cid or '')[:8]}: reason={stop_info['termination_reason'] or '-'} "
            f"fullyIdle={payload.get('fullyIdle')} error={stop_info['error'][:160] or '-'}",
        )

    try:
        sync_all(data_dir, hint_cid=cid, hint_mode=hint_mode, fast_only=bool(cid), stop_info=stop_info)
    except Exception as exc:
        log_msg(data_dir, f"Hook sync error ({hook_event}): {exc}")

    print(json.dumps(_hook_noop_response(hook_event), ensure_ascii=False))
    sys.stdout.flush()
