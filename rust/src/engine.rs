use crate::classifier::{
    classify_interruption, compose_title, inspect_tail_interruption, parse_iso_ts,
    read_persisted_input_drafts, strip_status_badges, truncate_summary,
};
use crate::config::{
    acquire_state_lock, default_app_data_roots, default_app_storage_paths, get_data_dir,
    is_active_state, is_cancelling_state, is_running_state, load_state, log_msg,
    normalize_theme_mode, now_unix_f64, save_state, save_state_if_changed, state_digest,
    MonitorConfig, MonitorState, PENDING_SETTLE_SEC, RECENT_TAIL_WINDOW_SEC, STATE_TTL_SEC,
    STOP_GRACE_SEC,
};
use crate::rpc::{
    extract_parent_reference_cid, extract_queued_user_messages, extract_side_question_ids,
    extract_side_question_titles, is_child_conversation, is_side_question_trajectory, LsBackend,
    RealLsBackend, RpcError, send_hook_wakeup, trajectories_have_run_status,
    trajectories_to_conversations, trajectory_run_state, trajectory_to_conversation,
    trajectory_update_time,
};
use crate::translator::{has_cjk, needs_translation};
use chrono::DateTime;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct EngineEnv {
    pub app_data_roots: Vec<PathBuf>,
    pub app_storage_paths: Vec<PathBuf>,
}

impl Default for EngineEnv {
    fn default() -> Self {
        Self {
            app_data_roots: default_app_data_roots(),
            app_storage_paths: default_app_storage_paths(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fingerprint {
    pub run_state: String,
    pub update_time: String,
    pub view_ts_bits: u64,
    pub step_count: i64,
    pub pinned: bool,
    pub title: String,
    pub has_bg_task: bool,
    pub draft_detail: String,
}

#[derive(Default)]
struct RuntimeCacheEntry {
    fingerprints: HashMap<String, Fingerprint>,
    side_fingerprints: HashMap<String, Fingerprint>,
    resolved_side_parents: HashMap<String, String>,
    unresolved_side_probes: HashMap<String, Instant>,
    last_snapshot: Option<Value>,
    last_snapshot_ts: Option<Instant>,
    last_sync_at: Option<String>,
    last_full_stream_check: Option<Instant>,
}

const UNRESOLVED_SIDE_PROBE_COOLDOWN_SEC: f64 = 15.0;
const PERIODIC_FULL_STREAM_CHECK_SEC: f64 = 30.0;

#[derive(Debug, Clone, Default)]
struct SideQuestionIndex {
    side_to_parent: HashMap<String, String>,
    parent_to_sides: HashMap<String, Vec<(String, String)>>,
    side_trajs: HashMap<String, Value>,
    prefetched_agent_updates: HashMap<String, Value>,
}

fn engine_cache() -> &'static Mutex<HashMap<PathBuf, RuntimeCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, RuntimeCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub fn reset_runtime_cache(data_dir: Option<&Path>) {
    if let Ok(mut guard) = engine_cache().lock() {
        match data_dir {
            None => guard.clear(),
            Some(d) => {
                guard.remove(&get_data_dir(Some(d)));
            }
        }
    }
}

pub fn get_cached_snapshot(data_dir: &Path, max_age_sec: f64) -> Option<Value> {
    let resolved = get_data_dir(Some(data_dir));
    let guard = engine_cache().lock().ok()?;
    let entry = guard.get(&resolved)?;
    let snap = entry.last_snapshot.as_ref()?;
    let ts = entry.last_snapshot_ts?;
    if ts.elapsed().as_secs_f64() > max_age_sec {
        return None;
    }
    Some(snap.clone())
}

fn utc_iso_from_unix(ts: f64) -> String {
    let secs = ts.floor() as i64;
    let nanos = ((ts - secs as f64).clamp(0.0, 0.999_999) * 1_000_000_000.0) as u32;
    DateTime::from_timestamp(secs, nanos)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339()
}

fn is_archived_traj(traj: &Value) -> bool {
    traj.get("annotations")
        .and_then(|a| a.get("archived"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn build_side_question_index_from_trajectories(
    trajectories: Option<&HashMap<String, Value>>,
    cached_parents: Option<&HashMap<String, String>>,
) -> SideQuestionIndex {
    let mut idx = SideQuestionIndex::default();
    let Some(map) = trajectories else {
        if let Some(cache) = cached_parents {
            for (sid, pid) in cache {
                if !pid.is_empty() {
                    idx.side_to_parent.insert(sid.clone(), pid.clone());
                }
            }
        }
        return idx;
    };

    let mut raw_parent: HashMap<String, String> = HashMap::new();
    let mut raw_titles: HashMap<String, String> = HashMap::new();
    let mut raw_order: Vec<(String, String)> = Vec::new();

    for (cid, traj) in map {
        if cid.is_empty() || !traj.is_object() {
            continue;
        }
        if is_side_question_trajectory(traj) {
            idx.side_trajs.insert(cid.clone(), traj.clone());
            let t_meta = traj.get("trajectoryMetadata");
            let parent = t_meta
                .and_then(|m| m.get("parentConversationId"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            let root = t_meta
                .and_then(|m| m.get("rootConversationId"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if !parent.is_empty() && parent != cid {
                raw_parent.entry(cid.clone()).or_insert_with(|| parent.to_string());
            } else if !root.is_empty() && root != cid {
                raw_parent.entry(cid.clone()).or_insert_with(|| root.to_string());
            }
            continue;
        }
        let conv_meta = traj.get("trajectoryMetadata");
        let p_id = conv_meta
            .and_then(|m| m.get("parentConversationId"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let r_id = conv_meta
            .and_then(|m| m.get("rootConversationId"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !p_id.is_empty() || (!r_id.is_empty() && r_id != cid) {
            continue;
        }
        let side_ids = extract_side_question_ids(traj);
        let side_titles = extract_side_question_titles(traj);
        for sid in side_ids {
            if sid == *cid {
                continue;
            }
            raw_parent.entry(sid.clone()).or_insert_with(|| cid.clone());
            if let Some(t) = side_titles.get(&sid) {
                raw_titles.entry(sid.clone()).or_insert_with(|| t.clone());
            }
            raw_order.push((cid.clone(), sid));
        }
    }

    if let Some(cache) = cached_parents {
        for (sid, pid) in cache {
            if !pid.is_empty() {
                raw_parent.entry(sid.clone()).or_insert_with(|| pid.clone());
            }
        }
    }

    let resolve_root = |start_sid: &str| -> Option<String> {
        let mut cur = start_sid.to_string();
        let mut visited = HashSet::new();
        visited.insert(cur.clone());
        for _ in 0..8 {
            let Some(next) = raw_parent.get(&cur) else {
                break;
            };
            if !visited.insert(next.clone()) {
                return None;
            }
            cur = next.clone();
            if !idx.side_trajs.contains_key(&cur) {
                return Some(cur);
            }
        }
        if cur != start_sid && !idx.side_trajs.contains_key(&cur) {
            Some(cur)
        } else {
            None
        }
    };

    let mut seen_per_parent: HashMap<String, HashSet<String>> = HashMap::new();
    for (_, sid) in &raw_order {
        if let Some(root_pid) = resolve_root(sid) {
            idx.side_to_parent.insert(sid.clone(), root_pid.clone());
            let title = raw_titles
                .get(sid)
                .cloned()
                .or_else(|| {
                    idx.side_trajs
                        .get(sid)
                        .and_then(|t| t.get("summary").and_then(|v| v.as_str()))
                        .map(|s| truncate_summary(s, 48))
                })
                .unwrap_or_default();
            if seen_per_parent
                .entry(root_pid.clone())
                .or_default()
                .insert(sid.clone())
            {
                idx.parent_to_sides
                    .entry(root_pid)
                    .or_default()
                    .push((sid.clone(), title));
            }
        }
    }

    let extra_sids: Vec<String> = raw_parent.keys().cloned().collect();
    for sid in extra_sids {
        if idx.side_to_parent.contains_key(&sid) {
            continue;
        }
        if let Some(root_pid) = resolve_root(&sid) {
            idx.side_to_parent.insert(sid.clone(), root_pid.clone());
            let title = raw_titles
                .get(&sid)
                .cloned()
                .or_else(|| {
                    idx.side_trajs
                        .get(&sid)
                        .and_then(|t| t.get("summary").and_then(|v| v.as_str()))
                        .map(|s| truncate_summary(s, 48))
                })
                .unwrap_or_default();
            if seen_per_parent
                .entry(root_pid.clone())
                .or_default()
                .insert(sid.clone())
            {
                idx.parent_to_sides
                    .entry(root_pid)
                    .or_default()
                    .push((sid, title));
            }
        }
    }

    idx
}

#[allow(clippy::too_many_arguments)]
fn resolve_unknown_side_parents(
    idx: &mut SideQuestionIndex,
    backend: &dyn LsBackend,
    addr: &str,
    csrf: &str,
    hint_cid: Option<&str>,
    force_full: bool,
    state: &MonitorState,
    bg_tasks_by_cid: &HashMap<String, Vec<Value>>,
    persisted_drafts: &HashMap<String, String>,
    resolved_cache: &mut HashMap<String, String>,
    unresolved_probes: &mut HashMap<String, Instant>,
) {
    let mut probe_sids: Vec<String> = Vec::new();
    let mut seen_probe = HashSet::new();

    if let Some(hcid) = hint_cid.filter(|s| !s.is_empty()) {
        if !idx.side_to_parent.contains_key(hcid)
            && idx.side_trajs.contains_key(hcid)
            && seen_probe.insert(hcid.to_string())
        {
            probe_sids.push(hcid.to_string());
        }
    }

    for (sid, traj) in &idx.side_trajs {
        if idx.side_to_parent.contains_key(sid) {
            unresolved_probes.remove(sid);
            continue;
        }
        let rs = trajectory_run_state(traj);
        let interesting = is_active_state(rs)
            || state.active_runs.contains_key(sid)
            || state.interrupted.contains_key(sid)
            || state.pending_interrupt_check.contains_key(sid)
            || bg_tasks_by_cid.contains_key(sid)
            || persisted_drafts.contains_key(sid);
        let recently_failed = !force_full
            && unresolved_probes
                .get(sid)
                .map(|t| t.elapsed().as_secs_f64() < UNRESOLVED_SIDE_PROBE_COOLDOWN_SEC)
                .unwrap_or(false);
        if interesting && !recently_failed && seen_probe.insert(sid.clone()) {
            probe_sids.push(sid.clone());
        }
    }

    for sid in probe_sids {
        let upd = backend.stream_agent_state_snapshot(&sid, addr, csrf);
        let parent_opt = extract_parent_reference_cid(&upd).filter(|p| !p.is_empty() && p != &sid);
        idx.prefetched_agent_updates.insert(sid.clone(), upd);
        if let Some(mut pid) = parent_opt {
            let mut visited = HashSet::new();
            visited.insert(sid.clone());
            while let Some(up) = idx.side_to_parent.get(&pid) {
                if !visited.insert(up.clone()) {
                    break;
                }
                pid = up.clone();
            }
            resolved_cache.insert(sid.clone(), pid.clone());
            unresolved_probes.remove(&sid);
            idx.side_to_parent.insert(sid.clone(), pid.clone());
            let title = idx
                .side_trajs
                .get(&sid)
                .and_then(|t| t.get("summary").and_then(|v| v.as_str()))
                .map(|s| truncate_summary(s, 48))
                .unwrap_or_default();
            let list = idx.parent_to_sides.entry(pid).or_default();
            if !list.iter().any(|(existing, _)| existing == &sid) {
                list.push((sid, title));
            }
        } else {
            unresolved_probes.insert(sid, Instant::now());
        }
    }
}

fn ensure_parent_conversations_included(
    trajectories: Option<&HashMap<String, Value>>,
    side_index: &SideQuestionIndex,
    state: &MonitorState,
    bg_tasks_by_cid: &HashMap<String, Vec<Value>>,
    convs: &mut Vec<Value>,
) {
    let Some(map) = trajectories else {
        return;
    };
    let mut existing_ids: HashSet<String> = convs
        .iter()
        .filter_map(|c| c.get("id").and_then(|v| v.as_str()).map(String::from))
        .collect();

    let mut parent_cids: HashSet<String> = HashSet::new();
    for (sid, traj) in &side_index.side_trajs {
        let rs = trajectory_run_state(traj);
        if is_active_state(rs)
            || state.active_runs.contains_key(sid)
            || state.interrupted.contains_key(sid)
            || state.pending_interrupt_check.contains_key(sid)
            || bg_tasks_by_cid.contains_key(sid)
        {
            if let Some(pid) = side_index.side_to_parent.get(sid) {
                parent_cids.insert(pid.clone());
            }
        }
    }
    for sid in state
        .active_runs
        .keys()
        .chain(state.interrupted.keys())
        .chain(state.pending_interrupt_check.keys())
        .chain(bg_tasks_by_cid.keys())
    {
        if let Some(pid) = side_index.side_to_parent.get(sid) {
            parent_cids.insert(pid.clone());
        }
    }

    for pid in parent_cids {
        if existing_ids.contains(&pid) {
            continue;
        }
        let Some(p_traj) = map.get(&pid) else {
            continue;
        };
        if is_side_question_trajectory(p_traj) {
            continue;
        }
        let has_running_side = side_index
            .parent_to_sides
            .get(&pid)
            .map(|list| {
                list.iter().any(|(sid, _)| {
                    side_index
                        .side_trajs
                        .get(sid)
                        .map(|t| is_running_state(trajectory_run_state(t)))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        if is_archived_traj(p_traj) && !has_running_side {
            continue;
        }
        let conv = trajectory_to_conversation(&pid, p_traj);
        if !is_child_conversation(&conv) {
            existing_ids.insert(pid);
            convs.push(conv);
        }
    }
}

fn format_side_interrupted_detail(side_title: &str, detail: &str) -> String {
    let prefix = if side_title.trim().is_empty() {
        "[侧边 /btw]".to_string()
    } else {
        format!("[侧边 /btw · {}]", side_title.trim())
    };
    if detail.trim().is_empty() {
        prefix
    } else {
        format!("{prefix} {detail}")
    }
}

fn side_sort_rank(run_state: &str, interrupted: bool, has_bg: bool, loaded: bool) -> u8 {
    if is_running_state(run_state) {
        0
    } else if is_cancelling_state(run_state) {
        1
    } else if interrupted {
        2
    } else if has_bg {
        3
    } else if loaded {
        4
    } else {
        5
    }
}

fn build_snapshot_payload(
    state: &MonitorState,
    convs: &[Value],
    bg_tasks_by_cid: &HashMap<String, Vec<Value>>,
    side_index: &SideQuestionIndex,
) -> Value {
    let cfg = &state.config;
    let managed_pins: HashSet<&str> = state.managed_pins.iter().map(|s| s.as_str()).collect();
    let mut rows: Vec<(u8, f64, Value)> = Vec::new();
    let mut running_cnt = 0usize;
    let mut interrupted_cnt = 0usize;
    let mut tasks_cnt = 0usize;
    let mut idle_cnt = 0usize;
    let mut pinned_cnt = 0usize;
    let mut side_running_cnt = 0usize;
    let mut side_interrupted_cnt = 0usize;
    let mut side_tasks_cnt = 0usize;

    for conv in convs {
        if is_child_conversation(conv) {
            continue;
        }
        let cid = conv.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let ann = conv.get("annotations").and_then(|v| v.as_object());
        let st = conv.get("state").and_then(|v| v.as_object());
        let meta = conv.get("metadata").and_then(|v| v.as_object());
        let own_run_state = st
            .and_then(|s| s.get("runState"))
            .and_then(|v| v.as_str())
            .unwrap_or("RUN_STATE_IDLE");
        let pinned = ann
            .and_then(|a| a.get("pinned"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let raw_title = ann
            .and_then(|a| a.get("title"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let summary = st
            .and_then(|s| s.get("summary"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let stripped = strip_status_badges(raw_title, Some(cfg));
        let display_title = if !stripped.is_empty() {
            stripped
        } else {
            let trunc = truncate_summary(summary, 64);
            if !trunc.is_empty() {
                trunc
            } else {
                let short: String = cid.chars().take(8).collect();
                format!("对话 {short}")
            }
        };

        let mut own_tasks = bg_tasks_by_cid.get(cid).cloned().unwrap_or_default();
        let own_update_time = st
            .and_then(|s| s.get("updateTime"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| meta.and_then(|m| m.get("createTime")).and_then(|v| v.as_str()))
            .unwrap_or("");
        let mut eff_update_time = own_update_time.to_string();
        let mut eff_update_ts = parse_iso_ts(own_update_time);

        let mut side_rows: Vec<(u8, f64, Value)> = Vec::new();
        let mut any_side_running = false;
        let mut any_side_cancelling = false;
        let mut any_side_task = false;
        let mut best_side_intr: Option<(f64, String, String, String, String)> = None;

        if let Some(sides) = side_index.parent_to_sides.get(cid) {
            for (sid, raw_s_title) in sides {
                let traj_opt = side_index.side_trajs.get(sid);
                let is_loaded = traj_opt.is_some();
                let s_run_state = traj_opt
                    .map(trajectory_run_state)
                    .or_else(|| state.active_runs.get(sid).map(|s| s.as_str()))
                    .unwrap_or("RUN_STATE_IDLE");
                if is_running_state(s_run_state) {
                    any_side_running = true;
                } else if is_cancelling_state(s_run_state) {
                    any_side_cancelling = true;
                }

                let s_intr = if !is_active_state(s_run_state) {
                    state.interrupted.get(sid).and_then(|v| v.as_object())
                } else {
                    None
                };
                let s_is_intr = s_intr.is_some();
                let s_tasks = bg_tasks_by_cid.get(sid).cloned().unwrap_or_default();
                let s_has_task = !s_tasks.is_empty();
                if s_has_task {
                    any_side_task = true;
                }

                let s_title = if !raw_s_title.trim().is_empty() {
                    raw_s_title.trim().to_string()
                } else if let Some(sum) = traj_opt
                    .and_then(|t| t.get("summary"))
                    .and_then(|v| v.as_str())
                    .map(|s| truncate_summary(s, 48))
                    .filter(|s| !s.is_empty())
                {
                    sum
                } else {
                    let short: String = sid.chars().take(8).collect();
                    format!("侧边对话 {short}")
                };

                for mut t in s_tasks.clone() {
                    if let Some(obj) = t.as_object_mut() {
                        obj.insert("sideQuestionId".into(), json!(sid));
                        obj.insert("sideQuestionTitle".into(), json!(s_title));
                    }
                    own_tasks.push(t);
                }

                let s_update_time = traj_opt
                    .map(trajectory_update_time)
                    .unwrap_or("")
                    .to_string();
                let s_update_ts = parse_iso_ts(&s_update_time);
                if is_loaded && s_update_ts > eff_update_ts {
                    eff_update_ts = s_update_ts;
                    eff_update_time = s_update_time.clone();
                }

                let s_reason = s_intr
                    .and_then(|i| i.get("reason"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let s_detail = s_intr
                    .and_then(|i| i.get("detail"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let s_at = s_intr
                    .and_then(|i| i.get("at"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                if s_is_intr {
                    let intr_ts = parse_iso_ts(&s_at).max(s_update_ts);
                    let replace = best_side_intr
                        .as_ref()
                        .map(|(best_ts, ..)| intr_ts >= *best_ts)
                        .unwrap_or(true);
                    if replace {
                        best_side_intr = Some((
                            intr_ts,
                            s_title.clone(),
                            s_reason.clone(),
                            s_detail.clone(),
                            s_at.clone(),
                        ));
                    }
                }

                let rank = side_sort_rank(s_run_state, s_is_intr, s_has_task, is_loaded);
                side_rows.push((
                    rank,
                    s_update_ts,
                    json!({
                        "id": sid,
                        "title": s_title,
                        "runState": s_run_state,
                        "interrupted": s_is_intr,
                        "interruptedReason": s_reason,
                        "interruptedDetail": s_detail,
                        "interruptedAt": s_at,
                        "hasBackgroundTask": s_has_task,
                        "backgroundTasks": s_tasks,
                        "updateTime": s_update_time,
                        "loaded": is_loaded,
                    }),
                ));
            }
        }

        side_rows.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
        });
        let side_questions: Vec<Value> = side_rows.into_iter().map(|(_, _, r)| r).collect();
        let side_count = side_questions.len();

        let eff_run_state = if is_running_state(own_run_state) || any_side_running {
            "RUN_STATE_RUNNING"
        } else if is_cancelling_state(own_run_state) || any_side_cancelling {
            "RUN_STATE_CANCELLING"
        } else {
            "RUN_STATE_IDLE"
        };

        let own_intr = if !is_active_state(eff_run_state) {
            state.interrupted.get(cid).and_then(|v| v.as_object())
        } else {
            None
        };
        let has_interrupted_side = !is_active_state(eff_run_state) && best_side_intr.is_some();
        let is_interrupted = own_intr.is_some() || has_interrupted_side;
        let (intr_reason, intr_detail, intr_at) = if let Some(intr) = own_intr {
            (
                intr.get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                intr.get("detail")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                intr.get("at")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            )
        } else if has_interrupted_side {
            if let Some((_, s_title, s_reason, s_detail, s_at)) = best_side_intr {
                (
                    s_reason,
                    format_side_interrupted_detail(&s_title, &s_detail),
                    s_at,
                )
            } else {
                (String::new(), String::new(), String::new())
            }
        } else {
            (String::new(), String::new(), String::new())
        };

        let has_bg_task = !own_tasks.is_empty();

        if any_side_running {
            side_running_cnt += 1;
        }
        if has_interrupted_side {
            side_interrupted_cnt += 1;
        }
        if any_side_task {
            side_tasks_cnt += 1;
        }

        if has_bg_task {
            tasks_cnt += 1;
        }
        let rank = if is_running_state(eff_run_state) {
            running_cnt += 1;
            0u8
        } else if is_interrupted {
            interrupted_cnt += 1;
            1u8
        } else if has_bg_task {
            2u8
        } else {
            idle_cnt += 1;
            if pinned {
                3u8
            } else {
                4u8
            }
        };
        if pinned {
            pinned_cnt += 1;
        }

        let is_managed_pin = managed_pins.contains(cid);
        let pin_hold_phase = if is_managed_pin {
            state
                .pin_watch
                .get(cid)
                .and_then(|v| v.get("phase"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
        } else {
            ""
        };

        let row = json!({
            "id": cid,
            "title": display_title,
            "rawTitle": raw_title,
            "summary": summary,
            "runState": eff_run_state,
            "mainRunState": own_run_state,
            "interrupted": is_interrupted,
            "interruptedReason": intr_reason,
            "interruptedDetail": intr_detail,
            "interruptedAt": intr_at,
            "hasBackgroundTask": has_bg_task,
            "backgroundTasks": own_tasks,
            "pinned": pinned,
            "managedPin": is_managed_pin,
            "pinHoldPhase": pin_hold_phase,
            "starred": ann.and_then(|a| a.get("starred")).and_then(|v| v.as_bool()).unwrap_or(false),
            "tags": ann.and_then(|a| a.get("tags")).cloned().unwrap_or_else(|| json!([])),
            "updateTime": eff_update_time,
            "projectId": meta.and_then(|m| m.get("projectId")).and_then(|v| v.as_str()).unwrap_or(""),
            "sideQuestions": side_questions,
            "sideQuestionCount": side_count,
            "hasRunningSideQuestion": any_side_running,
            "hasInterruptedSideQuestion": has_interrupted_side,
            "hasSideBackgroundTask": any_side_task,
        });
        rows.push((rank, eff_update_ts, row));
    }

    rows.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    let final_rows: Vec<Value> = rows.into_iter().map(|(_, _, r)| r).collect();

    json!({
        "connected": true,
        "config": cfg,
        "conversations": final_rows,
        "counts": {
            "running": running_cnt,
            "interrupted": interrupted_cnt,
            "tasks": tasks_cnt,
            "idle": idle_cnt,
            "pinned": pinned_cnt,
            "managedPins": managed_pins.len(),
            "sideRunning": side_running_cnt,
            "sideInterrupted": side_interrupted_cnt,
            "sideTasks": side_tasks_cnt,
        },
        "lastSyncAt": state.last_sync_at,
    })
}

fn record_interrupted(
    interrupted: &mut BTreeMap<String, Value>,
    dismissed: &mut BTreeMap<String, String>,
    cid: &str,
    reason: &str,
    detail: &str,
    ts: f64,
    sig: &str,
) {
    interrupted.insert(
        cid.to_string(),
        json!({
            "reason": reason,
            "detail": detail,
            "at": utc_iso_from_unix(ts),
            "sig": sig,
        }),
    );
    if dismissed.get(cid).map(|s| s.as_str()) == Some(sig) {
        dismissed.remove(cid);
    }
}

fn is_not_found_rpc_error(err: &RpcError) -> bool {
    match err {
        RpcError::Http(400 | 404, _) => true,
        RpcError::Http(_, msg) => {
            let low = msg.to_ascii_lowercase();
            low.contains("not_found")
                || low.contains("not found")
                || low.contains("no such file")
                || low.contains("does not exist")
        }
        RpcError::Transport(_) => false,
    }
}

fn clear_tracking_for_cid(state: &mut MonitorState, managed_pins: &mut HashSet<String>, cid: &str) {
    managed_pins.remove(cid);
    state.pin_watch.remove(cid);
    state.managed_titles.remove(cid);
    state.active_runs.remove(cid);
    state.stop_grace.remove(cid);
    state.interrupted.remove(cid);
    state.pending_interrupt_check.remove(cid);
    state.clean_stop.remove(cid);
    state.user_canceled.remove(cid);
}

fn extract_traj_metrics(conv: &Value, traj: Option<&Value>) -> (f64, f64, i64) {
    let c_view = conv
        .get("annotations")
        .and_then(|a| a.get("lastUserViewTime"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let t_view = traj
        .and_then(|t| t.get("annotations"))
        .and_then(|a| a.get("lastUserViewTime"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let view_ts = parse_iso_ts(c_view).max(parse_iso_ts(t_view));
    let input_ts = traj
        .and_then(|t| t.get("lastUserInputTime"))
        .and_then(|v| v.as_str())
        .map(parse_iso_ts)
        .unwrap_or(0.0);
    let last_input_step = traj
        .and_then(|t| t.get("lastUserInputStepIndex"))
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(-1);
    (view_ts, input_ts, last_input_step)
}

fn collect_view_times(
    trajectories: Option<&HashMap<String, Value>>,
    by_id: &HashMap<String, Value>,
    side_index: &SideQuestionIndex,
) -> HashMap<String, f64> {
    let mut views: HashMap<String, f64> = HashMap::new();
    if let Some(trajs) = trajectories {
        for (t_cid, t_info) in trajs {
            let vt = t_info
                .get("annotations")
                .and_then(|a| a.get("lastUserViewTime"))
                .and_then(|v| v.as_str())
                .map(parse_iso_ts)
                .unwrap_or(0.0);
            if is_side_question_trajectory(t_info) || side_index.side_to_parent.contains_key(t_cid)
            {
                if vt > 0.0 {
                    if let Some(pid) = side_index.side_to_parent.get(t_cid) {
                        let cur = views.get(pid).copied().unwrap_or(0.0);
                        if vt > cur {
                            views.insert(pid.clone(), vt);
                        }
                    }
                }
                continue;
            }
            let t_meta = t_info.get("trajectoryMetadata");
            let parent = t_meta
                .and_then(|m| m.get("parentConversationId"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let root_id = t_meta
                .and_then(|m| m.get("rootConversationId"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !parent.is_empty() || (!root_id.is_empty() && root_id != t_cid) {
                continue;
            }
            if vt > 0.0 {
                let cur = views.get(t_cid).copied().unwrap_or(0.0);
                if vt > cur {
                    views.insert(t_cid.clone(), vt);
                }
            }
        }
    }
    for (c_cid, conv) in by_id {
        if is_child_conversation(conv) {
            continue;
        }
        let vt = conv
            .get("annotations")
            .and_then(|a| a.get("lastUserViewTime"))
            .and_then(|v| v.as_str())
            .map(parse_iso_ts)
            .unwrap_or(0.0);
        let cur = views.get(c_cid).copied().unwrap_or(0.0);
        if vt > cur {
            views.insert(c_cid.clone(), vt);
        }
    }
    views
}

fn max_other_view_ts(views: &HashMap<String, f64>, target_cid: &str) -> f64 {
    views
        .iter()
        .filter(|(k, _)| k.as_str() != target_cid)
        .map(|(_, v)| *v)
        .fold(0.0, f64::max)
}

fn merge_side_inputs(prev: Option<&Value>, current: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    let mut merged = BTreeMap::new();
    if let Some(obj) = prev.and_then(|p| p.get("side_inputs")).and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(ts) = v.as_f64() {
                if ts > 0.0 {
                    merged.insert(k.clone(), ts);
                }
            }
        }
    }
    for (k, &ts) in current {
        if ts > 0.0 {
            let entry = merged.entry(k.clone()).or_insert(0.0);
            if ts > *entry {
                *entry = ts;
            }
        }
    }
    merged
}

fn side_inputs_bumped(prev: Option<&Value>, current: &BTreeMap<String, f64>) -> bool {
    let prev_map = prev.and_then(|p| p.get("side_inputs")).and_then(|v| v.as_object());
    for (sid, &ts) in current {
        if ts <= 0.0 {
            continue;
        }
        let prev_ts = prev_map
            .and_then(|m| m.get(sid))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        if ts > prev_ts + 1e-6 {
            return true;
        }
    }
    false
}

fn record_running_pin_watch(
    pin_watch: &mut BTreeMap<String, Value>,
    cid: &str,
    now: f64,
    input_ts: f64,
    last_input_step: i64,
    side_inputs: &BTreeMap<String, f64>,
) {
    let prev = pin_watch.get(cid);
    let started_ts = prev
        .filter(|p| p.get("phase").and_then(|v| v.as_str()) == Some("running"))
        .and_then(|p| p.get("run_started_ts").and_then(|v| v.as_f64()))
        .unwrap_or(now);
    let prev_in = prev
        .and_then(|p| p.get("input_ts").and_then(|v| v.as_f64()))
        .unwrap_or(0.0);
    let prev_step = prev
        .and_then(|p| p.get("last_input_step").and_then(|v| v.as_i64()))
        .unwrap_or(-1);
    let merged_sides = merge_side_inputs(prev, side_inputs);
    let mut obj = Map::new();
    obj.insert("phase".into(), json!("running"));
    obj.insert("run_started_ts".into(), json!(started_ts));
    obj.insert("view_at_stop".into(), json!(0.0));
    obj.insert("clicked_view_ts".into(), json!(0.0));
    obj.insert("input_ts".into(), json!(prev_in.max(input_ts)));
    obj.insert("last_input_step".into(), json!(prev_step.max(last_input_step)));
    if !merged_sides.is_empty() {
        obj.insert("side_inputs".into(), json!(merged_sides));
    }
    pin_watch.insert(cid.to_string(), Value::Object(obj));
}

fn reset_idle_pin_watch(
    view_ts: f64,
    other_max_view_ts: f64,
    has_queued: bool,
    input_ts: f64,
    last_input_step: i64,
    side_inputs: &BTreeMap<String, f64>,
) -> Value {
    let (phase, clicked_ts) = if has_queued {
        ("queued_wait", 0.0)
    } else if view_ts > 0.0 && view_ts > other_max_view_ts + 1e-6 {
        ("viewing", view_ts)
    } else {
        ("awaiting_click", 0.0)
    };
    let mut obj = Map::new();
    obj.insert("phase".into(), json!(phase));
    obj.insert("view_at_stop".into(), json!(view_ts));
    obj.insert("clicked_view_ts".into(), json!(clicked_ts));
    obj.insert("input_ts".into(), json!(input_ts));
    obj.insert("last_input_step".into(), json!(last_input_step));
    if !side_inputs.is_empty() {
        obj.insert("side_inputs".into(), json!(side_inputs));
    }
    Value::Object(obj)
}

#[allow(clippy::too_many_arguments)]
fn reconcile_idle_managed_pin(
    cid: &str,
    cur_pinned: bool,
    has_queued: bool,
    can_unpin_check: bool,
    view_ts: f64,
    other_max_view_ts: f64,
    input_ts: f64,
    last_input_step: i64,
    side_inputs: &BTreeMap<String, f64>,
    trajectories_ok: bool,
    cfg: &MonitorConfig,
    managed_pins: &mut HashSet<String>,
    pin_watch: &mut BTreeMap<String, Value>,
    patch: &mut Map<String, Value>,
) {
    if !managed_pins.contains(cid) {
        pin_watch.remove(cid);
        return;
    }
    if !cur_pinned {
        managed_pins.remove(cid);
        pin_watch.remove(cid);
        return;
    }
    if !cfg.auto_pin || !cfg.unpin_after_view {
        patch.insert("pinned".into(), json!(false));
        managed_pins.remove(cid);
        pin_watch.remove(cid);
        return;
    }
    if !trajectories_ok {
        return;
    }

    let entry_opt = pin_watch.get(cid).cloned();
    let merged_sides = merge_side_inputs(entry_opt.as_ref(), side_inputs);
    let is_missing_or_running = entry_opt
        .as_ref()
        .and_then(|e| e.get("phase").and_then(|v| v.as_str()))
        .map(|ph| ph == "running")
        .unwrap_or(true);

    if is_missing_or_running {
        let prev_in = entry_opt
            .as_ref()
            .and_then(|e| e.get("input_ts").and_then(|v| v.as_f64()))
            .unwrap_or(0.0);
        let prev_step = entry_opt
            .as_ref()
            .and_then(|e| e.get("last_input_step").and_then(|v| v.as_i64()))
            .unwrap_or(-1);
        pin_watch.insert(
            cid.to_string(),
            reset_idle_pin_watch(
                view_ts,
                other_max_view_ts,
                has_queued,
                prev_in.max(input_ts),
                prev_step.max(last_input_step),
                &merged_sides,
            ),
        );
        return;
    }

    let mut entry = entry_opt.unwrap();
    let prev_in = entry.get("input_ts").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let prev_step = entry
        .get("last_input_step")
        .and_then(|v| v.as_i64())
        .unwrap_or(-1);
    let side_input_bumped = side_inputs.iter().any(|(sid, &ts)| {
        if ts <= 0.0 {
            return false;
        }
        let prev_ts = entry
            .get("side_inputs")
            .and_then(|v| v.get(sid))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        ts > prev_ts + 1e-6
    });
    let input_bumped = (input_ts > prev_in + 1e-6)
        || (last_input_step >= 0 && prev_step >= 0 && last_input_step > prev_step)
        || side_input_bumped;
    let was_queued = entry.get("phase").and_then(|v| v.as_str()) == Some("queued_wait");

    if has_queued || input_bumped || was_queued {
        pin_watch.insert(
            cid.to_string(),
            reset_idle_pin_watch(
                view_ts,
                other_max_view_ts,
                has_queued,
                prev_in.max(input_ts),
                prev_step.max(last_input_step),
                &merged_sides,
            ),
        );
        return;
    }

    let phase = entry.get("phase").and_then(|v| v.as_str()).unwrap_or("");
    let view_at_stop = entry
        .get("view_at_stop")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    if phase == "awaiting_click" && view_ts > view_at_stop + 1e-6 {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("phase".into(), json!("viewing"));
            obj.insert("clicked_view_ts".into(), json!(view_ts));
            obj.insert("view_at_stop".into(), json!(view_ts));
            if !merged_sides.is_empty() {
                obj.insert("side_inputs".into(), json!(merged_sides));
            }
        }
        pin_watch.insert(cid.to_string(), entry.clone());
    }

    let phase_now = entry.get("phase").and_then(|v| v.as_str()).unwrap_or("");
    let clicked_view_ts = entry
        .get("clicked_view_ts")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    if can_unpin_check && phase_now == "viewing" && other_max_view_ts > clicked_view_ts + 1e-6 {
        patch.insert("pinned".into(), json!(false));
        managed_pins.remove(cid);
        pin_watch.remove(cid);
    }
}

#[derive(Debug, Clone, Default)]
pub struct StopInfo {
    pub termination_reason: String,
    pub error: String,
}

fn apply_stop_hint(
    state: &mut MonitorState,
    env: &EngineEnv,
    cid: &str,
    now: f64,
    stop_info: Option<&StopInfo>,
) {
    state.stop_grace.insert(cid.to_string(), now + STOP_GRACE_SEC);
    state.pending_interrupt_check.remove(cid);
    let Some(info) = stop_info else {
        return;
    };

    let term_reason = info.termination_reason.trim().to_ascii_uppercase();
    let err_msg = info.error.trim();
    if term_reason == "USER_CANCELED" {
        state.user_canceled.insert(cid.to_string(), now);
        state.interrupted.remove(cid);
        return;
    }

    let mut classified = classify_interruption(err_msg, &term_reason)
        .map(|(r, d)| (r.to_string(), d));
    let tail = inspect_tail_interruption(cid, &env.app_data_roots);
    if classified.is_none() && (term_reason == "ERROR" || !err_msg.is_empty()) {
        if let Some(ref t) = tail {
            if t.kind == "explicit" {
                classified = Some((t.reason.clone(), t.detail.clone()));
            }
        }
    }

    if let Some((reason, detail)) = classified {
        let sig = tail
            .as_ref()
            .map(|t| t.sig.clone())
            .unwrap_or_else(|| format!("stop:{}", now as i64));
        record_interrupted(
            &mut state.interrupted,
            &mut state.dismissed_interruptions,
            cid,
            &reason,
            &detail,
            now,
            &sig,
        );
    } else {
        state.clean_stop.insert(cid.to_string(), now);
        state.interrupted.remove(cid);
    }
}

#[allow(clippy::too_many_arguments)]
fn reconcile_title_patch(
    cid: &str,
    cur_title: &str,
    summary: &str,
    run_state: &str,
    is_interrupted: bool,
    has_bg_task: bool,
    cfg: &MonitorConfig,
    managed_titles: &mut BTreeMap<String, Value>,
    translated_title: Option<&str>,
) -> Option<String> {
    let clean_title = strip_status_badges(cur_title, Some(cfg));
    let raw_base = if !clean_title.is_empty() {
        clean_title
    } else {
        truncate_summary(summary, 36)
    };
    if raw_base.is_empty() {
        return None;
    }

    let tr_clean = translated_title.unwrap_or("").trim();
    let base_title = if !tr_clean.is_empty() {
        tr_clean.to_string()
    } else {
        raw_base
    };

    let desired_title = compose_title(&base_title, run_state, is_interrupted, cfg, has_bg_task);
    if desired_title != base_title {
        managed_titles.insert(
            cid.to_string(),
            json!({
                "had_custom_title": true,
                "badged_title_written": desired_title,
            }),
        );
        return (cur_title != desired_title).then_some(desired_title);
    }

    managed_titles.remove(cid);
    if !base_title.is_empty() && cur_title != base_title {
        return Some(base_title);
    }
    None
}

fn is_live_pending_reason(r: Option<&str>) -> bool {
    matches!(r, Some("queued" | "draft"))
}

#[allow(clippy::too_many_arguments)]
fn reconcile_trajectory_idle_state(
    cid: &str,
    prev_run_state: Option<&str>,
    fp_changed: bool,
    is_pin_watched: bool,
    can_check_live: bool,
    force_full: bool,
    hint_cid: Option<&str>,
    draft_detail: &str,
    now: f64,
    prefetched_upd: Option<Value>,
    addr: &str,
    csrf: &str,
    backend: &dyn LsBackend,
    env: &EngineEnv,
    state: &mut MonitorState,
) -> bool {
    let existing_reason = state
        .interrupted
        .get(cid)
        .and_then(|v| v.get("reason"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let has_undismissed_draft = !draft_detail.is_empty()
        && state
            .dismissed_interruptions
            .get(cid)
            .map(|s| s.as_str() != format!("draft:{draft_detail}"))
            .unwrap_or(true);
    let is_hot_cid = force_full
        || fp_changed
        || hint_cid == Some(cid)
        || prev_run_state.map(is_active_state).unwrap_or(false)
        || is_pin_watched
        || state.pending_interrupt_check.contains_key(cid)
        || is_live_pending_reason(existing_reason.as_deref())
        || has_undismissed_draft
        || state
            .dismissed_interruptions
            .get(cid)
            .map(|s| s.starts_with("queued:"))
            .unwrap_or(false);

    if prev_run_state.map(is_cancelling_state).unwrap_or(false) {
        state.user_canceled.insert(cid.to_string(), now);
        state.interrupted.remove(cid);
        state.pending_interrupt_check.remove(cid);
    } else if state.user_canceled.contains_key(cid) || state.clean_stop.contains_key(cid) {
        state.pending_interrupt_check.remove(cid);
    } else if (!state.interrupted.contains_key(cid)
        || is_live_pending_reason(existing_reason.as_deref()))
        && can_check_live
    {
        let tail = inspect_tail_interruption(cid, &env.app_data_roots);
        if let Some(ref t) = tail.as_ref().filter(|t| t.kind == "explicit") {
            let is_recent = prev_run_state.map(is_running_state).unwrap_or(false)
                || state.pending_interrupt_check.contains_key(cid)
                || ((now - t.ts) < RECENT_TAIL_WINDOW_SEC);
            if is_recent
                && state.dismissed_interruptions.get(cid).map(|s| s.as_str())
                    != Some(t.sig.as_str())
            {
                record_interrupted(
                    &mut state.interrupted,
                    &mut state.dismissed_interruptions,
                    cid,
                    &t.reason,
                    &t.detail,
                    t.ts,
                    &t.sig,
                );
                state.pending_interrupt_check.remove(cid);
            }
        } else if prev_run_state.map(is_running_state).unwrap_or(false) {
            state.pending_interrupt_check.insert(cid.to_string(), now);
        } else if let Some(&p_ts) = state.pending_interrupt_check.get(cid) {
            if (now - p_ts) >= PENDING_SETTLE_SEC {
                state.pending_interrupt_check.remove(cid);
                if let Some(ref t) = tail {
                    if (t.kind == "explicit" || t.kind == "incomplete")
                        && state.dismissed_interruptions.get(cid).map(|s| s.as_str())
                            != Some(t.sig.as_str())
                    {
                        record_interrupted(
                            &mut state.interrupted,
                            &mut state.dismissed_interruptions,
                            cid,
                            &t.reason,
                            &t.detail,
                            now,
                            &t.sig,
                        );
                    }
                }
            }
        }
    }

    let existing_reason_now = state
        .interrupted
        .get(cid)
        .and_then(|v| v.get("reason"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let mut has_queued_live = existing_reason_now.as_deref() == Some("queued");
    let need_stream_check = can_check_live
        && is_hot_cid
        && (existing_reason_now.is_none()
            || is_live_pending_reason(existing_reason_now.as_deref())
            || is_pin_watched);
    if need_stream_check {
        let agent_upd = prefetched_upd
            .unwrap_or_else(|| backend.stream_agent_state_snapshot(cid, addr, csrf));
        let queued_msgs = extract_queued_user_messages(&agent_upd);
        has_queued_live = !queued_msgs.is_empty();
        if existing_reason_now.is_none() || is_live_pending_reason(existing_reason_now.as_deref()) {
            if !queued_msgs.is_empty() {
                let msg_ids: Vec<&str> = queued_msgs
                    .iter()
                    .map(|m| m.get("id").and_then(|v| v.as_str()).unwrap_or(""))
                    .collect();
                let joined = msg_ids.join(",");
                let q_sig = if joined.is_empty() {
                    format!("queued:{}", queued_msgs.len())
                } else {
                    format!("queued:{joined}")
                };
                if state.dismissed_interruptions.get(cid).map(|s| s.as_str())
                    != Some(q_sig.as_str())
                {
                    record_interrupted(
                        &mut state.interrupted,
                        &mut state.dismissed_interruptions,
                        cid,
                        "queued",
                        &format!("队列中有 {} 条待发送消息", queued_msgs.len()),
                        now,
                        &q_sig,
                    );
                } else if is_live_pending_reason(existing_reason_now.as_deref()) {
                    state.interrupted.remove(cid);
                }
            } else if !draft_detail.is_empty() {
                let d_sig = format!("draft:{draft_detail}");
                if state.dismissed_interruptions.get(cid).map(|s| s.as_str())
                    != Some(d_sig.as_str())
                {
                    record_interrupted(
                        &mut state.interrupted,
                        &mut state.dismissed_interruptions,
                        cid,
                        "draft",
                        draft_detail,
                        now,
                        &d_sig,
                    );
                } else if is_live_pending_reason(existing_reason_now.as_deref()) {
                    state.interrupted.remove(cid);
                }
            } else if is_live_pending_reason(existing_reason_now.as_deref()) {
                state.interrupted.remove(cid);
            }
            if queued_msgs.is_empty()
                && state
                    .dismissed_interruptions
                    .get(cid)
                    .map(|s| s.starts_with("queued:"))
                    .unwrap_or(false)
            {
                state.dismissed_interruptions.remove(cid);
            }
            if draft_detail.is_empty()
                && state
                    .dismissed_interruptions
                    .get(cid)
                    .map(|s| s.starts_with("draft:"))
                    .unwrap_or(false)
            {
                state.dismissed_interruptions.remove(cid);
            }
        }
    }

    has_queued_live
}

struct SideRollup {
    any_running: bool,
    any_cancelling: bool,
    any_bg_task: bool,
    any_queued_live: bool,
    any_interrupted: bool,
    max_input_ts: f64,
    side_inputs: BTreeMap<String, f64>,
}

#[allow(clippy::too_many_arguments)]
fn reconcile_side_questions_for_parent(
    parent_cid: &str,
    is_parent_managed_pin: bool,
    fast_only: bool,
    force_full: bool,
    hint_cid: Option<&str>,
    hint_mode: Option<&str>,
    now: f64,
    addr: &str,
    csrf: &str,
    backend: &dyn LsBackend,
    env: &EngineEnv,
    persisted_drafts: &HashMap<String, String>,
    bg_tasks_by_cid: &HashMap<String, Vec<Value>>,
    side_index: &mut SideQuestionIndex,
    side_fingerprints: &mut HashMap<String, Fingerprint>,
    state: &mut MonitorState,
) -> SideRollup {
    let mut rollup = SideRollup {
        any_running: false,
        any_cancelling: false,
        any_bg_task: false,
        any_queued_live: false,
        any_interrupted: false,
        max_input_ts: 0.0,
        side_inputs: BTreeMap::new(),
    };

    let side_ids: Vec<String> = side_index
        .parent_to_sides
        .get(parent_cid)
        .map(|v| v.iter().map(|(sid, _)| sid.clone()).collect())
        .unwrap_or_default();

    for sid in side_ids {
        let traj_opt = side_index.side_trajs.get(&sid);
        let has_bg = bg_tasks_by_cid
            .get(&sid)
            .map(|v| !v.is_empty())
            .unwrap_or(false);
        let draft_detail = persisted_drafts.get(&sid).cloned().unwrap_or_default();
        let was_tracked = state.active_runs.contains_key(&sid)
            || state.interrupted.contains_key(&sid)
            || state.pending_interrupt_check.contains_key(&sid)
            || state.stop_grace.contains_key(&sid)
            || state.clean_stop.contains_key(&sid)
            || state.user_canceled.contains_key(&sid)
            || hint_cid == Some(sid.as_str());

        if traj_opt.is_none() && !has_bg && draft_detail.is_empty() && !was_tracked {
            continue;
        }

        let s_input_ts = traj_opt
            .and_then(|t| t.get("lastUserInputTime"))
            .and_then(|v| v.as_str())
            .map(parse_iso_ts)
            .unwrap_or(0.0);
        if s_input_ts > 0.0 {
            rollup.side_inputs.insert(sid.clone(), s_input_ts);
            if s_input_ts > rollup.max_input_ts {
                rollup.max_input_ts = s_input_ts;
            }
        }

        let mut s_run_state = traj_opt
            .map(trajectory_run_state)
            .unwrap_or("RUN_STATE_IDLE")
            .to_string();

        if hint_cid == Some(sid.as_str()) {
            if hint_mode == Some("running") && s_run_state == "RUN_STATE_IDLE" {
                s_run_state = "RUN_STATE_RUNNING".to_string();
            } else if hint_mode == Some("stopping") {
                s_run_state = "RUN_STATE_IDLE".to_string();
            }
        } else if state.stop_grace.contains_key(&sid) && is_active_state(&s_run_state) {
            let prev_s_in = state
                .pin_watch
                .get(parent_cid)
                .and_then(|p| p.get("side_inputs"))
                .and_then(|m| m.get(&sid))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            if prev_s_in > 0.0 && s_input_ts > prev_s_in + 1e-6 {
                state.stop_grace.remove(&sid);
            } else {
                s_run_state = "RUN_STATE_IDLE".to_string();
            }
        }

        let s_update_time = traj_opt
            .map(trajectory_update_time)
            .unwrap_or("")
            .to_string();
        let s_step_count = traj_opt
            .and_then(|t| t.get("stepCount"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        let s_fp = Fingerprint {
            run_state: s_run_state.clone(),
            update_time: s_update_time,
            view_ts_bits: 0,
            step_count: s_step_count,
            pinned: false,
            title: String::new(),
            has_bg_task: has_bg,
            draft_detail: draft_detail.clone(),
        };
        let s_fp_changed = side_fingerprints
            .get(&sid)
            .map(|p| p != &s_fp)
            .unwrap_or(true);

        if is_running_state(&s_run_state) {
            rollup.any_running = true;
            state.interrupted.remove(&sid);
            state.pending_interrupt_check.remove(&sid);
            state.clean_stop.remove(&sid);
            state.user_canceled.remove(&sid);
            state.active_runs.insert(sid.clone(), s_run_state.clone());
        } else if is_cancelling_state(&s_run_state) {
            rollup.any_cancelling = true;
            state.user_canceled.insert(sid.clone(), now);
            state.interrupted.remove(&sid);
            state.pending_interrupt_check.remove(&sid);
            state.active_runs.insert(sid.clone(), s_run_state.clone());
        } else {
            let prev_s_run = state.active_runs.remove(&sid);
            let can_check_live = !fast_only || hint_cid == Some(sid.as_str());
            let prefetched = side_index.prefetched_agent_updates.remove(&sid);
            let s_queued = reconcile_trajectory_idle_state(
                &sid,
                prev_s_run.as_deref(),
                s_fp_changed,
                is_parent_managed_pin,
                can_check_live,
                force_full,
                hint_cid,
                &draft_detail,
                now,
                prefetched,
                addr,
                csrf,
                backend,
                env,
                state,
            );
            if s_queued {
                rollup.any_queued_live = true;
            }
        }

        if has_bg {
            rollup.any_bg_task = true;
        }
        if state.interrupted.contains_key(&sid) {
            rollup.any_interrupted = true;
        }
        if let Some(traj_mut) = side_index.side_trajs.get_mut(&sid) {
            if let Some(obj) = traj_mut.as_object_mut() {
                let status_str = match s_run_state.as_str() {
                    "RUN_STATE_RUNNING" => "CASCADE_RUN_STATUS_RUNNING",
                    "RUN_STATE_CANCELLING" => "CASCADE_RUN_STATUS_CANCELLING",
                    _ => "CASCADE_RUN_STATUS_IDLE",
                };
                obj.insert("status".into(), json!(status_str));
            }
        }
        side_fingerprints.insert(sid, s_fp);
    }

    rollup
}

#[allow(clippy::too_many_arguments)]
pub fn sync_all_with(
    backend: &dyn LsBackend,
    env: &EngineEnv,
    data_dir: Option<&Path>,
    hint_cid: Option<&str>,
    hint_mode: Option<&str>,
    fast_only: bool,
    stop_info: Option<&StopInfo>,
    force_full: bool,
) -> Value {
    let resolved_dir = get_data_dir(data_dir);
    let Some((addr, csrf)) = backend.find_language_server_info(false, Some(&resolved_dir)) else {
        return json!({ "ok": false, "error": "Language Server 未运行", "changes": 0 });
    };

    let Some(_lock) = acquire_state_lock(&resolved_dir, 2.0) else {
        return json!({ "ok": false, "error": "状态文件锁繁忙", "changes": 0 });
    };
    let mut state = load_state(&resolved_dir);
    let prev_digest = state_digest(&state);
    let cfg = state.config.clone();
    let now = now_unix_f64();

    let (
        mut fingerprints,
        mut side_fingerprints,
        mut resolved_side_parents,
        mut unresolved_side_probes,
        last_full_stream_check,
    ) = engine_cache()
        .lock()
        .ok()
        .and_then(|c| {
            c.get(&resolved_dir).map(|e| {
                (
                    e.fingerprints.clone(),
                    e.side_fingerprints.clone(),
                    e.resolved_side_parents.clone(),
                    e.unresolved_side_probes.clone(),
                    e.last_full_stream_check,
                )
            })
        })
        .unwrap_or_default();

    let periodic_full = !fast_only
        && last_full_stream_check
            .map(|t| t.elapsed().as_secs_f64() >= PERIODIC_FULL_STREAM_CHECK_SEC)
            .unwrap_or(false);
    let effective_force_full = force_full || periodic_full;

    state.stop_grace.retain(|_, v| *v > now);
    state.clean_stop.retain(|_, v| (now - *v) < STATE_TTL_SEC);
    state
        .user_canceled
        .retain(|_, v| (now - *v) < STATE_TTL_SEC);
    state
        .pending_interrupt_check
        .retain(|_, v| (now - *v) < STATE_TTL_SEC);

    let mut managed_pins: HashSet<String> = state.managed_pins.iter().cloned().collect();

    let bg_tasks_by_cid = backend.list_background_tasks(&addr, &csrf);
    let trajectories = backend.list_cascade_trajectories(&addr, &csrf);
    let use_traj_convs = trajectories_have_run_status(trajectories.as_ref());
    let persisted_drafts = read_persisted_input_drafts(&env.app_storage_paths);

    let is_known_child_cid = |target_cid: &str| -> bool {
        let Some(traj) = trajectories.as_ref().and_then(|m| m.get(target_cid)) else {
            return false;
        };
        if is_side_question_trajectory(traj) {
            return false;
        }
        let meta = traj.get("trajectoryMetadata");
        let parent = meta
            .and_then(|m| m.get("parentConversationId"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let root_id = meta
            .and_then(|m| m.get("rootConversationId"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        !parent.is_empty() || (!root_id.is_empty() && root_id != target_cid)
    };

    if let Some(hcid) = hint_cid.filter(|s| !s.is_empty()) {
        if !is_known_child_cid(hcid) {
            if hint_mode == Some("running") {
                state.stop_grace.remove(hcid);
                state.interrupted.remove(hcid);
                state.pending_interrupt_check.remove(hcid);
                state.clean_stop.remove(hcid);
                state.user_canceled.remove(hcid);
            } else if hint_mode == Some("stopping") {
                apply_stop_hint(&mut state, env, hcid, now, stop_info);
            }
        }
    }

    let mut side_index = build_side_question_index_from_trajectories(
        trajectories.as_ref(),
        Some(&resolved_side_parents),
    );
    resolve_unknown_side_parents(
        &mut side_index,
        backend,
        &addr,
        &csrf,
        hint_cid,
        effective_force_full,
        &state,
        &bg_tasks_by_cid,
        &persisted_drafts,
        &mut resolved_side_parents,
        &mut unresolved_side_probes,
    );

    let mut convs: Vec<Value> = Vec::new();
    let mut by_id: HashMap<String, Value> = HashMap::new();
    if !fast_only {
        convs = if use_traj_convs {
            trajectories_to_conversations(trajectories.as_ref(), 50, false)
        } else {
            backend
                .list_all_conversations(&addr, &csrf, 50, 1)
                .unwrap_or_default()
        };
        if trajectories.is_some() {
            ensure_parent_conversations_included(
                trajectories.as_ref(),
                &side_index,
                &state,
                &bg_tasks_by_cid,
                &mut convs,
            );
        }
        for c in &convs {
            if let Some(id) = c.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                by_id.insert(id.to_string(), c.clone());
            }
        }
    }

    let mut tracked_ids: HashSet<String> = HashSet::new();
    tracked_ids.extend(managed_pins.iter().cloned());
    tracked_ids.extend(state.pin_watch.keys().cloned());
    tracked_ids.extend(state.managed_titles.keys().cloned());
    tracked_ids.extend(state.active_runs.keys().cloned());
    tracked_ids.extend(state.interrupted.keys().cloned());
    tracked_ids.extend(state.pending_interrupt_check.keys().cloned());
    tracked_ids.extend(bg_tasks_by_cid.keys().cloned());
    for (sid, traj) in &side_index.side_trajs {
        if is_active_state(trajectory_run_state(traj)) || persisted_drafts.contains_key(sid) {
            tracked_ids.insert(sid.clone());
        }
    }
    if let Some(hcid) = hint_cid.filter(|s| !s.is_empty()) {
        tracked_ids.insert(hcid.to_string());
    }

    // Resolve any tracked side-question CIDs to their top-level parent CIDs.
    let mut resolved_parent_ids: HashSet<String> = HashSet::new();
    for tid in &tracked_ids {
        if let Some(pid) = side_index.side_to_parent.get(tid) {
            resolved_parent_ids.insert(pid.clone());
        } else if !side_index.side_trajs.contains_key(tid) {
            resolved_parent_ids.insert(tid.clone());
        }
    }

    for tid in resolved_parent_ids {
        if !by_id.contains_key(&tid) {
            if use_traj_convs {
                if let Some(traj) = trajectories.as_ref().and_then(|m| m.get(&tid)) {
                    if is_side_question_trajectory(traj) {
                        continue;
                    }
                    let conv = trajectory_to_conversation(&tid, traj);
                    by_id.insert(tid, conv);
                    continue;
                }
            }
            match backend.rpc_conversation(
                "GetConversation",
                &json!({ "conversationId": tid }),
                &addr,
                &csrf,
            ) {
                Ok(conv) => {
                    if conv
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(|s| !s.is_empty())
                        .unwrap_or(false)
                    {
                        by_id.insert(tid, conv);
                    }
                }
                Err(ref err) if is_not_found_rpc_error(err) => {
                    // If `trajectories` didn't expose `tid` yet (e.g. brand-new /btw hook),
                    // check parentReferences before assuming it's deleted.
                    if hint_cid == Some(tid.as_str()) {
                        let upd = backend.stream_agent_state_snapshot(&tid, &addr, &csrf);
                        if let Some(pid) = extract_parent_reference_cid(&upd)
                            .filter(|p| !p.is_empty() && p != &tid)
                        {
                            resolved_side_parents.insert(tid.clone(), pid.clone());
                            unresolved_side_probes.remove(&tid);
                            side_index.side_to_parent.insert(tid.clone(), pid.clone());
                            side_index.prefetched_agent_updates.insert(tid.clone(), upd);
                            let list = side_index.parent_to_sides.entry(pid.clone()).or_default();
                            if !list.iter().any(|(existing, _)| existing == &tid) {
                                list.push((tid.clone(), String::new()));
                            }
                            if !by_id.contains_key(&pid) {
                                if let Ok(pconv) = backend.rpc_conversation(
                                    "GetConversation",
                                    &json!({ "conversationId": pid }),
                                    &addr,
                                    &csrf,
                                ) {
                                    if pconv
                                        .get("id")
                                        .and_then(|v| v.as_str())
                                        .map(|s| !s.is_empty())
                                        .unwrap_or(false)
                                    {
                                        by_id.insert(pid, pconv);
                                    }
                                }
                            }
                            continue;
                        }
                    }
                    clear_tracking_for_cid(&mut state, &mut managed_pins, &tid);
                    state.dismissed_interruptions.remove(&tid);
                }
                Err(_) => {}
            }
        }
    }

    if !fast_only {
        for (pid, conv) in &by_id {
            if is_child_conversation(conv) {
                continue;
            }
            let archived = conv
                .get("annotations")
                .and_then(|a| a.get("archived"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let has_running_side = side_index
                .parent_to_sides
                .get(pid)
                .map(|list| {
                    list.iter().any(|(sid, _)| {
                        side_index
                            .side_trajs
                            .get(sid)
                            .map(|t| is_running_state(trajectory_run_state(t)))
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            if (!archived || has_running_side)
                && !convs
                    .iter()
                    .any(|c| c.get("id").and_then(|v| v.as_str()) == Some(pid.as_str()))
            {
                convs.push(conv.clone());
            }
        }
    }

    let view_ts_by_cid = collect_view_times(trajectories.as_ref(), &by_id, &side_index);
    let trajectories_ok = trajectories.is_some() || !view_ts_by_cid.is_empty();

    let translations: HashMap<String, String> = if cfg.auto_translate {
        let mut candidates = Vec::new();
        for conv in by_id.values() {
            if is_child_conversation(conv) {
                continue;
            }
            let c_title = conv
                .get("annotations")
                .and_then(|a| a.get("title"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let c_sum = conv
                .get("state")
                .and_then(|s| s.get("summary"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let stripped = strip_status_badges(c_title, Some(&cfg));
            let raw_base = if !stripped.is_empty() {
                stripped
            } else {
                truncate_summary(c_sum, 36)
            };
            if !raw_base.is_empty() && needs_translation(&raw_base) {
                candidates.push(raw_base);
            }
        }
        if candidates.is_empty() {
            HashMap::new()
        } else {
            backend.translate_titles(&candidates, &resolved_dir, !fast_only, 10)
        }
    } else {
        HashMap::new()
    };

    let mut changes = 0usize;
    let mut running_count = 0usize;
    let cids: Vec<String> = by_id.keys().cloned().collect();

    for cid in cids {
        let mut conv = by_id.get(&cid).cloned().unwrap_or(Value::Null);
        let cur_pinned = conv
            .get("annotations")
            .and_then(|a| a.get("pinned"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let cur_title = conv
            .get("annotations")
            .and_then(|a| a.get("title"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        if is_child_conversation(&conv) {
            let had_pin = managed_pins.contains(&cid) && cur_pinned;
            clear_tracking_for_cid(&mut state, &mut managed_pins, &cid);
            let mut patch = Map::new();
            if had_pin {
                patch.insert("pinned".into(), json!(false));
            }
            let clean = strip_status_badges(&cur_title, Some(&cfg));
            if cur_title != clean && !clean.is_empty() {
                patch.insert("title".into(), json!(clean));
            }
            if !patch.is_empty() {
                if backend
                    .rpc_conversation(
                        "UpdateConversation",
                        &json!({ "conversationId": cid, "annotations": patch }),
                        &addr,
                        &csrf,
                    )
                    .is_ok()
                {
                    if let Some(ann) = conv.get_mut("annotations").and_then(|v| v.as_object_mut()) {
                        for (k, v) in patch {
                            ann.insert(k, v);
                        }
                    }
                    by_id.insert(cid, conv);
                    changes += 1;
                }
            }
            continue;
        }

        let is_archived = conv
            .get("annotations")
            .and_then(|a| a.get("archived"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let has_running_side = side_index
            .parent_to_sides
            .get(&cid)
            .map(|list| {
                list.iter().any(|(sid, _)| {
                    side_index
                        .side_trajs
                        .get(sid)
                        .map(|t| is_active_state(trajectory_run_state(t)))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        let raw_run_state = conv
            .get("state")
            .and_then(|s| s.get("runState"))
            .and_then(|v| v.as_str())
            .unwrap_or("RUN_STATE_IDLE");
        let hinted_running = hint_cid == Some(cid.as_str()) && hint_mode == Some("running");
        if is_archived && !is_active_state(raw_run_state) && !has_running_side && !hinted_running {
            let need_unpin = managed_pins.contains(&cid) && cur_pinned;
            let mut unpin_ok = true;
            if need_unpin {
                match backend.rpc_conversation(
                    "UpdateConversation",
                    &json!({ "conversationId": cid, "annotations": { "pinned": false } }),
                    &addr,
                    &csrf,
                ) {
                    Ok(_) => {
                        if let Some(ann) =
                            conv.get_mut("annotations").and_then(|v| v.as_object_mut())
                        {
                            ann.insert("pinned".into(), json!(false));
                        }
                        changes += 1;
                    }
                    Err(ref exc) if is_not_found_rpc_error(exc) => {
                        state.dismissed_interruptions.remove(&cid);
                    }
                    Err(exc) => {
                        unpin_ok = false;
                        let short: String = cid.chars().take(8).collect();
                        log_msg(
                            &resolved_dir,
                            &format!("Failed unpin archived {short}: {exc}"),
                        );
                    }
                }
            }
            if unpin_ok {
                clear_tracking_for_cid(&mut state, &mut managed_pins, &cid);
            }
            continue;
        }

        let (raw_view_ts, own_input_ts, last_input_step) = extract_traj_metrics(
            &conv,
            trajectories.as_ref().and_then(|t| t.get(&cid)),
        );
        let view_ts = raw_view_ts.max(view_ts_by_cid.get(&cid).copied().unwrap_or(0.0));
        let other_max_view_ts = max_other_view_ts(&view_ts_by_cid, &cid);

        let mut own_run_state = conv
            .get("state")
            .and_then(|s| s.get("runState"))
            .and_then(|v| v.as_str())
            .unwrap_or("RUN_STATE_IDLE")
            .to_string();

        if hint_cid == Some(cid.as_str()) {
            if hint_mode == Some("running") && own_run_state == "RUN_STATE_IDLE" {
                own_run_state = "RUN_STATE_RUNNING".to_string();
            } else if hint_mode == Some("stopping") {
                own_run_state = "RUN_STATE_IDLE".to_string();
            }
        } else if state.stop_grace.contains_key(&cid) && is_active_state(&own_run_state) {
            let pw_in = state
                .pin_watch
                .get(&cid)
                .and_then(|p| p.get("input_ts").and_then(|v| v.as_f64()))
                .unwrap_or(0.0);
            if pw_in > 0.0 && own_input_ts > pw_in + 1e-6 {
                state.stop_grace.remove(&cid);
            } else {
                own_run_state = "RUN_STATE_IDLE".to_string();
            }
        }

        let own_has_bg_task = bg_tasks_by_cid
            .get(&cid)
            .map(|v| !v.is_empty())
            .unwrap_or(false);
        let draft_detail = persisted_drafts.get(&cid).cloned().unwrap_or_default();
        let update_time = conv
            .get("state")
            .and_then(|s| s.get("updateTime"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let step_count = conv
            .get("state")
            .and_then(|s| s.get("stepCount"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        let fp = Fingerprint {
            run_state: own_run_state.clone(),
            update_time: update_time.clone(),
            view_ts_bits: view_ts.to_bits(),
            step_count,
            pinned: cur_pinned,
            title: cur_title.clone(),
            has_bg_task: own_has_bg_task,
            draft_detail: draft_detail.clone(),
        };
        let fp_changed = fingerprints.get(&cid).map(|p| p != &fp).unwrap_or(true);
        let is_managed_pin_now = managed_pins.contains(&cid);

        let mut own_has_queued_live = false;
        let can_check_live_own = !fast_only || hint_cid == Some(cid.as_str());
        if is_running_state(&own_run_state) {
            state.interrupted.remove(&cid);
            state.pending_interrupt_check.remove(&cid);
            state.clean_stop.remove(&cid);
            state.user_canceled.remove(&cid);
            state.active_runs.insert(cid.clone(), own_run_state.clone());
        } else if is_cancelling_state(&own_run_state) {
            state.user_canceled.insert(cid.clone(), now);
            state.interrupted.remove(&cid);
            state.pending_interrupt_check.remove(&cid);
            state.active_runs.insert(cid.clone(), own_run_state.clone());
        } else {
            let prev_run_state = state.active_runs.remove(&cid);
            own_has_queued_live = reconcile_trajectory_idle_state(
                &cid,
                prev_run_state.as_deref(),
                fp_changed,
                is_managed_pin_now,
                can_check_live_own,
                effective_force_full,
                hint_cid,
                &draft_detail,
                now,
                None,
                &addr,
                &csrf,
                backend,
                env,
                &mut state,
            );
        }

        let side_rollup = reconcile_side_questions_for_parent(
            &cid,
            is_managed_pin_now,
            fast_only,
            effective_force_full,
            hint_cid,
            hint_mode,
            now,
            &addr,
            &csrf,
            backend,
            env,
            &persisted_drafts,
            &bg_tasks_by_cid,
            &mut side_index,
            &mut side_fingerprints,
            &mut state,
        );

        let eff_run_state = if is_running_state(&own_run_state) || side_rollup.any_running {
            "RUN_STATE_RUNNING".to_string()
        } else if is_cancelling_state(&own_run_state) || side_rollup.any_cancelling {
            "RUN_STATE_CANCELLING".to_string()
        } else {
            "RUN_STATE_IDLE".to_string()
        };
        let has_bg_task = own_has_bg_task || side_rollup.any_bg_task;
        let eff_has_queued_live = own_has_queued_live || side_rollup.any_queued_live;
        let eff_input_ts = own_input_ts.max(side_rollup.max_input_ts);
        let was_parent_or_side_active = state
            .pin_watch
            .get(&cid)
            .and_then(|p| p.get("phase").and_then(|v| v.as_str()))
            == Some("running");
        let prev_managed_pin = managed_pins.contains(&cid);
        let prev_pin_watch = state.pin_watch.get(&cid).cloned();
        let prev_managed_title = state.managed_titles.get(&cid).cloned();

        let mut patch = Map::new();
        if is_running_state(&eff_run_state) {
            running_count += 1;
            if cfg.auto_pin {
                if !cur_pinned {
                    let prev_in = prev_pin_watch
                        .as_ref()
                        .and_then(|p| p.get("input_ts").and_then(|v| v.as_f64()))
                        .unwrap_or(0.0);
                    let new_turn_started = (eff_input_ts > prev_in + 1e-6)
                        || (side_rollup.any_running
                            && side_inputs_bumped(
                                prev_pin_watch.as_ref(),
                                &side_rollup.side_inputs,
                            ));
                    if was_parent_or_side_active && managed_pins.contains(&cid) && !new_turn_started
                    {
                        managed_pins.remove(&cid);
                        state.pin_watch.remove(&cid);
                    } else {
                        patch.insert("pinned".into(), json!(true));
                        managed_pins.insert(cid.clone());
                    }
                }
                if managed_pins.contains(&cid) {
                    record_running_pin_watch(
                        &mut state.pin_watch,
                        &cid,
                        now,
                        eff_input_ts,
                        last_input_step,
                        &side_rollup.side_inputs,
                    );
                }
            } else {
                if managed_pins.contains(&cid) && cur_pinned {
                    patch.insert("pinned".into(), json!(false));
                }
                managed_pins.remove(&cid);
                state.pin_watch.remove(&cid);
            }
        } else if is_cancelling_state(&eff_run_state) {
            if managed_pins.contains(&cid) && !cur_pinned {
                managed_pins.remove(&cid);
                state.pin_watch.remove(&cid);
            }
        } else {
            let can_unpin_check = !fast_only
                || hint_cid == Some(cid.as_str())
                || hint_cid
                    .and_then(|h| side_index.side_to_parent.get(h))
                    .map(|p| p == &cid)
                    .unwrap_or(false);
            reconcile_idle_managed_pin(
                &cid,
                cur_pinned,
                eff_has_queued_live,
                can_unpin_check,
                view_ts,
                other_max_view_ts,
                eff_input_ts,
                last_input_step,
                &side_rollup.side_inputs,
                trajectories_ok,
                &cfg,
                &mut managed_pins,
                &mut state.pin_watch,
                &mut patch,
            );
        }

        let is_interrupted = !is_active_state(&eff_run_state)
            && (state.interrupted.contains_key(&cid) || side_rollup.any_interrupted);
        let summary_str = conv
            .get("state")
            .and_then(|s| s.get("summary"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let stripped_for_tr = strip_status_badges(&cur_title, Some(&cfg));
        let raw_base_for_tr = if !stripped_for_tr.is_empty() {
            stripped_for_tr
        } else {
            truncate_summary(summary_str, 36)
        };
        let tr_title = translations.get(&raw_base_for_tr).map(|s| s.as_str());
        if let Some(new_title) = reconcile_title_patch(
            &cid,
            &cur_title,
            summary_str,
            &eff_run_state,
            is_interrupted,
            has_bg_task,
            &cfg,
            &mut state.managed_titles,
            tr_title,
        ) {
            patch.insert("title".into(), json!(new_title));
        }

        let mut eff_pinned = cur_pinned;
        let mut eff_title = cur_title.clone();
        if !patch.is_empty() {
            match backend.rpc_conversation(
                "UpdateConversation",
                &json!({ "conversationId": cid, "annotations": patch }),
                &addr,
                &csrf,
            ) {
                Ok(_) => {
                    if let Some(p) = patch.get("pinned").and_then(|v| v.as_bool()) {
                        eff_pinned = p;
                    }
                    if let Some(t) = patch.get("title").and_then(|v| v.as_str()) {
                        eff_title = t.to_string();
                    }
                    if let Some(ann) = conv.get_mut("annotations").and_then(|v| v.as_object_mut()) {
                        for (k, v) in &patch {
                            ann.insert(k.clone(), v.clone());
                        }
                    }
                    changes += 1;
                    let short: String = cid.chars().take(8).collect();
                    log_msg(
                        &resolved_dir,
                        &format!(
                            "Updated {short} ({eff_run_state}, interrupted={is_interrupted}, task={has_bg_task}): {}",
                            Value::Object(patch)
                        ),
                    );
                }
                Err(exc) => {
                    let short: String = cid.chars().take(8).collect();
                    if is_not_found_rpc_error(&exc) {
                        clear_tracking_for_cid(&mut state, &mut managed_pins, &cid);
                        state.dismissed_interruptions.remove(&cid);
                        log_msg(
                            &resolved_dir,
                            &format!("Cleared tracking for missing conversation {short}: {exc}"),
                        );
                    } else {
                        // Roll back tentative pin/title tracking when LS rejects the patch.
                        if patch.contains_key("pinned") {
                            if prev_managed_pin {
                                managed_pins.insert(cid.clone());
                            } else {
                                managed_pins.remove(&cid);
                            }
                            if let Some(pw) = prev_pin_watch {
                                state.pin_watch.insert(cid.clone(), pw);
                            } else {
                                state.pin_watch.remove(&cid);
                            }
                        }
                        if patch.contains_key("title") {
                            if let Some(mt) = prev_managed_title {
                                state.managed_titles.insert(cid.clone(), mt);
                            } else {
                                state.managed_titles.remove(&cid);
                            }
                        }
                        log_msg(
                            &resolved_dir,
                            &format!("Failed UpdateConversation {short}: {exc}"),
                        );
                    }
                }
            }
        }

        if let Some(st) = conv.get_mut("state").and_then(|v| v.as_object_mut()) {
            st.insert("runState".into(), json!(own_run_state));
        }
        for c in &mut convs {
            if c.get("id").and_then(|v| v.as_str()) == Some(cid.as_str()) {
                *c = conv.clone();
                break;
            }
        }

        fingerprints.insert(
            cid,
            Fingerprint {
                run_state: own_run_state,
                update_time,
                view_ts_bits: view_ts.to_bits(),
                step_count,
                pinned: eff_pinned,
                title: eff_title,
                has_bg_task: own_has_bg_task,
                draft_detail,
            },
        );
    }

    if !fast_only {
        fingerprints.retain(|k, _| by_id.contains_key(k));
        side_fingerprints
            .retain(|k, _| side_index.side_trajs.contains_key(k) || side_index.side_to_parent.contains_key(k));
        resolved_side_parents.retain(|k, _| side_index.side_trajs.contains_key(k));
        unresolved_side_probes.retain(|k, _| side_index.side_trajs.contains_key(k));
    }
    state.pin_watch.retain(|k, _| managed_pins.contains(k));
    let mut sorted_pins: Vec<String> = managed_pins.iter().cloned().collect();
    sorted_pins.sort();
    state.managed_pins = sorted_pins;
    state.last_sync_at = Some(utc_iso_from_unix(now));
    save_state_if_changed(&resolved_dir, &state, Some(&prev_digest));

    let snapshot_payload = if !fast_only {
        Some(build_snapshot_payload(
            &state,
            &convs,
            &bg_tasks_by_cid,
            &side_index,
        ))
    } else {
        None
    };

    if let Ok(mut guard) = engine_cache().lock() {
        let entry = guard.entry(resolved_dir).or_default();
        entry.fingerprints = fingerprints;
        entry.side_fingerprints = side_fingerprints;
        entry.resolved_side_parents = resolved_side_parents;
        entry.unresolved_side_probes = unresolved_side_probes;
        entry.last_sync_at = state.last_sync_at.clone();
        if effective_force_full || (!fast_only && entry.last_full_stream_check.is_none()) {
            entry.last_full_stream_check = Some(Instant::now());
        }
        if let Some(snap) = snapshot_payload {
            entry.last_snapshot = Some(snap);
            entry.last_snapshot_ts = Some(Instant::now());
        } else if changes > 0 {
            entry.last_snapshot = None;
        }
    }

    let has_active = running_count > 0
        || !managed_pins.is_empty()
        || !bg_tasks_by_cid.is_empty()
        || !state.active_runs.is_empty();
    let has_pending = !state.pending_interrupt_check.is_empty();

    json!({
        "ok": true,
        "changes": changes,
        "total": by_id.len(),
        "has_active": has_active,
        "has_pending": has_pending,
    })
}

pub fn sync_all(
    data_dir: Option<&Path>,
    hint_cid: Option<&str>,
    hint_mode: Option<&str>,
    fast_only: bool,
    stop_info: Option<&StopInfo>,
    force_full: bool,
) -> Value {
    sync_all_with(
        &RealLsBackend,
        &EngineEnv::default(),
        data_dir,
        hint_cid,
        hint_mode,
        fast_only,
        stop_info,
        force_full,
    )
}

pub fn get_snapshot_with(backend: &dyn LsBackend, data_dir: Option<&Path>) -> Value {
    let resolved_dir = get_data_dir(data_dir);
    let mut state = load_state(&resolved_dir);
    let (mut cached_parents, mut unresolved_probes, mem_last_sync) = engine_cache()
        .lock()
        .ok()
        .and_then(|c| {
            c.get(&resolved_dir).map(|e| {
                (
                    e.resolved_side_parents.clone(),
                    e.unresolved_side_probes.clone(),
                    e.last_sync_at.clone(),
                )
            })
        })
        .unwrap_or_default();
    if let Some(ts) = mem_last_sync {
        state.last_sync_at = Some(ts);
    }
    let cfg = state.config.clone();
    let Some((addr, csrf)) = backend.find_language_server_info(false, Some(&resolved_dir)) else {
        return json!({
            "connected": false,
            "error": "未检测到运行中的 Antigravity Language Server",
            "config": cfg,
            "conversations": [],
            "counts": {"running": 0, "interrupted": 0, "tasks": 0, "idle": 0, "pinned": 0, "managedPins": 0, "sideRunning": 0, "sideInterrupted": 0, "sideTasks": 0},
            "lastSyncAt": state.last_sync_at,
        });
    };

    let trajectories = backend.list_cascade_trajectories(&addr, &csrf);
    let bg_tasks_by_cid = backend.list_background_tasks(&addr, &csrf);
    let empty_drafts: HashMap<String, String> = HashMap::new();
    let mut side_index = build_side_question_index_from_trajectories(
        trajectories.as_ref(),
        Some(&cached_parents),
    );
    resolve_unknown_side_parents(
        &mut side_index,
        backend,
        &addr,
        &csrf,
        None,
        false,
        &state,
        &bg_tasks_by_cid,
        &empty_drafts,
        &mut cached_parents,
        &mut unresolved_probes,
    );
    let mut convs = if trajectories_have_run_status(trajectories.as_ref()) {
        trajectories_to_conversations(trajectories.as_ref(), 50, false)
    } else {
        backend
            .list_all_conversations(&addr, &csrf, 50, 1)
            .unwrap_or_default()
    };
    if trajectories.is_some() {
        ensure_parent_conversations_included(
            trajectories.as_ref(),
            &side_index,
            &state,
            &bg_tasks_by_cid,
            &mut convs,
        );
    }
    let snap = build_snapshot_payload(&state, &convs, &bg_tasks_by_cid, &side_index);
    if let Ok(mut guard) = engine_cache().lock() {
        let entry = guard.entry(resolved_dir).or_default();
        entry.resolved_side_parents = cached_parents;
        entry.unresolved_side_probes = unresolved_probes;
        entry.last_snapshot = Some(snap.clone());
        entry.last_snapshot_ts = Some(Instant::now());
    }
    snap
}

pub fn get_snapshot(data_dir: Option<&Path>) -> Value {
    get_snapshot_with(&RealLsBackend, data_dir)
}

pub fn set_manual_pin_with(
    backend: &dyn LsBackend,
    data_dir: Option<&Path>,
    cid: &str,
    pinned: bool,
) -> Result<Value, String> {
    let resolved_dir = get_data_dir(data_dir);
    let Some((addr, csrf)) = backend.find_language_server_info(false, Some(&resolved_dir)) else {
        return Err("Language Server 未连接".to_string());
    };
    let res = backend
        .rpc_conversation(
            "UpdateConversation",
            &json!({ "conversationId": cid, "annotations": { "pinned": pinned } }),
            &addr,
            &csrf,
        )
        .map_err(|e| e.to_string())?;
    {
        if let Some(_lock) = acquire_state_lock(&resolved_dir, 5.0) {
            let mut state = load_state(&resolved_dir);
            state.managed_pins.retain(|p| p != cid);
            state.managed_pins.sort();
            state.pin_watch.remove(cid);
            save_state(&resolved_dir, &state);
            if let Ok(mut guard) = engine_cache().lock() {
                if let Some(entry) = guard.get_mut(&resolved_dir) {
                    entry.last_snapshot = None;
                }
            }
        }
    }
    Ok(res)
}

pub fn set_manual_pin(data_dir: Option<&Path>, cid: &str, pinned: bool) -> Result<Value, String> {
    set_manual_pin_with(&RealLsBackend, data_dir, cid, pinned)
}

pub fn clear_interrupted_with(
    backend: &dyn LsBackend,
    env: &EngineEnv,
    data_dir: Option<&Path>,
    cid: Option<&str>,
) -> Value {
    let resolved_dir = get_data_dir(data_dir);
    let (mut cached_parents, mut unresolved_probes) = engine_cache()
        .lock()
        .ok()
        .and_then(|c| {
            c.get(&resolved_dir)
                .map(|e| (e.resolved_side_parents.clone(), e.unresolved_side_probes.clone()))
        })
        .unwrap_or_default();
    let ls_info = backend.find_language_server_info(false, Some(&resolved_dir));
    let trajectories = ls_info
        .as_ref()
        .and_then(|(addr, csrf)| backend.list_cascade_trajectories(addr, csrf));
    let mut side_index = build_side_question_index_from_trajectories(
        trajectories.as_ref(),
        Some(&cached_parents),
    );

    {
        let Some(_lock) = acquire_state_lock(&resolved_dir, 5.0) else {
            return json!({ "ok": false, "error": "状态文件锁繁忙", "changes": 0 });
        };
        let mut state = load_state(&resolved_dir);
        if let Some((ref addr, ref csrf)) = ls_info {
            let empty_tasks: HashMap<String, Vec<Value>> = HashMap::new();
            let empty_drafts: HashMap<String, String> = HashMap::new();
            resolve_unknown_side_parents(
                &mut side_index,
                backend,
                addr,
                csrf,
                None,
                true,
                &state,
                &empty_tasks,
                &empty_drafts,
                &mut cached_parents,
                &mut unresolved_probes,
            );
            if let Ok(mut guard) = engine_cache().lock() {
                let entry = guard.entry(resolved_dir.clone()).or_default();
                entry.resolved_side_parents = cached_parents;
                entry.unresolved_side_probes = unresolved_probes;
            }
        }
        if let Some(target_cid) = cid.filter(|s| !s.is_empty()) {
            let mut clear_ids = vec![target_cid.to_string()];
            if let Some(sides) = side_index.parent_to_sides.get(target_cid) {
                for (sid, _) in sides {
                    if !clear_ids.iter().any(|x| x == sid) {
                        clear_ids.push(sid.clone());
                    }
                }
            }
            for item_cid in clear_ids {
                if let Some(info) = state.interrupted.remove(&item_cid) {
                    if let Some(sig) = info
                        .get("sig")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        state
                            .dismissed_interruptions
                            .insert(item_cid.clone(), sig.to_string());
                    }
                }
                state.pending_interrupt_check.remove(&item_cid);
            }
        } else {
            let entries: Vec<(String, Value)> = state
                .interrupted
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (item_cid, info) in entries {
                if let Some(sig) = info.get("sig").and_then(|v| v.as_str()).filter(|s| !s.is_empty())
                {
                    state.dismissed_interruptions.insert(item_cid, sig.to_string());
                }
            }
            state.interrupted.clear();
            state.pending_interrupt_check.clear();
        }
        save_state(&resolved_dir, &state);
    }
    sync_all_with(backend, env, Some(&resolved_dir), None, None, false, None, true)
}

pub fn clear_interrupted(data_dir: Option<&Path>, cid: Option<&str>) -> Value {
    clear_interrupted_with(&RealLsBackend, &EngineEnv::default(), data_dir, cid)
}

#[derive(Default)]
pub struct ConfigPatch {
    pub auto_pin: Option<bool>,
    pub unpin_after_view: Option<bool>,
    pub title_badge: Option<bool>,
    pub interrupted_badge: Option<bool>,
    pub interrupted_badge_pos: Option<String>,
    pub task_badge: Option<bool>,
    pub auto_translate: Option<bool>,
    pub theme_mode: Option<String>,
}

impl ConfigPatch {
    pub fn affects_sync(&self) -> bool {
        self.auto_pin.is_some()
            || self.unpin_after_view.is_some()
            || self.title_badge.is_some()
            || self.interrupted_badge.is_some()
            || self.interrupted_badge_pos.is_some()
            || self.task_badge.is_some()
            || self.auto_translate.is_some()
    }
}

pub fn update_config_with(
    backend: &dyn LsBackend,
    env: &EngineEnv,
    data_dir: Option<&Path>,
    patch: ConfigPatch,
) -> MonitorConfig {
    let resolved_dir = get_data_dir(data_dir);
    let affects_sync = patch.affects_sync();
    let mut saved_cfg: Option<MonitorConfig> = None;
    {
        if let Some(_lock) = acquire_state_lock(&resolved_dir, 5.0) {
            let mut state = load_state(&resolved_dir);
            if let Some(v) = patch.auto_pin {
                state.config.auto_pin = v;
            }
            if let Some(v) = patch.unpin_after_view {
                state.config.unpin_after_view = v;
            }
            if let Some(v) = patch.title_badge {
                state.config.title_badge = v;
            }
            if let Some(v) = patch.interrupted_badge {
                state.config.interrupted_badge = v;
            }
            if let Some(pos) = patch.interrupted_badge_pos {
                if pos == "left" || pos == "right" {
                    state.config.interrupted_badge_pos = pos;
                }
            }
            if let Some(v) = patch.task_badge {
                state.config.task_badge = v;
            }
            if let Some(v) = patch.auto_translate {
                state.config.auto_translate = v;
            }
            if let Some(mode) = patch.theme_mode {
                if let Some(norm) = normalize_theme_mode(&mode) {
                    state.config.theme_mode = norm.to_string();
                }
            }
            save_state(&resolved_dir, &state);
            saved_cfg = Some(state.config);
        }
    }
    if affects_sync {
        sync_all_with(backend, env, Some(&resolved_dir), None, None, false, None, true);
        load_state(&resolved_dir).config
    } else {
        let cfg = saved_cfg.unwrap_or_else(|| load_state(&resolved_dir).config);
        if let Ok(mut cache) = engine_cache().lock() {
            if let Some(entry) = cache.get_mut(&resolved_dir) {
                if let Some(Value::Object(ref mut obj)) = entry.last_snapshot {
                    if let Ok(cfg_val) = serde_json::to_value(&cfg) {
                        obj.insert("config".into(), cfg_val);
                    }
                }
            }
        }
        cfg
    }
}

pub fn update_config(data_dir: Option<&Path>, patch: ConfigPatch) -> MonitorConfig {
    update_config_with(&RealLsBackend, &EngineEnv::default(), data_dir, patch)
}

pub fn translate_all_titles_with(
    backend: &dyn LsBackend,
    data_dir: Option<&Path>,
    max_pages: usize,
) -> Value {
    let resolved_dir = get_data_dir(data_dir);
    let Some((addr, csrf)) = backend.find_language_server_info(false, Some(&resolved_dir)) else {
        return json!({"ok": false, "error": "Language Server 未连接", "translated": 0, "scanned": 0, "items": []});
    };

    let trajectories = backend.list_cascade_trajectories(&addr, &csrf);
    let (mut cached_parents, mut unresolved_probes) = engine_cache()
        .lock()
        .ok()
        .and_then(|c| {
            c.get(&resolved_dir)
                .map(|e| (e.resolved_side_parents.clone(), e.unresolved_side_probes.clone()))
        })
        .unwrap_or_default();
    let mut side_index = build_side_question_index_from_trajectories(
        trajectories.as_ref(),
        Some(&cached_parents),
    );
    let bg_tasks_by_cid = backend.list_background_tasks(&addr, &csrf);

    let Some(_lock) = acquire_state_lock(&resolved_dir, 5.0) else {
        return json!({"ok": false, "error": "状态文件锁繁忙", "translated": 0, "scanned": 0, "items": []});
    };
    let mut state = load_state(&resolved_dir);
    let empty_drafts: HashMap<String, String> = HashMap::new();
    resolve_unknown_side_parents(
        &mut side_index,
        backend,
        &addr,
        &csrf,
        None,
        false,
        &state,
        &bg_tasks_by_cid,
        &empty_drafts,
        &mut cached_parents,
        &mut unresolved_probes,
    );
    let convs = if trajectories_have_run_status(trajectories.as_ref()) {
        trajectories_to_conversations(trajectories.as_ref(), 50 * max_pages, false)
    } else {
        backend
            .list_all_conversations(&addr, &csrf, 50, max_pages)
            .unwrap_or_default()
    };
    let cfg = state.config.clone();

    let mut pending: Vec<(Value, String)> = Vec::new();
    for conv in &convs {
        if is_child_conversation(conv) {
            continue;
        }
        let ann_title = conv
            .get("annotations")
            .and_then(|a| a.get("title"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let st_sum = conv
            .get("state")
            .and_then(|s| s.get("summary"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let stripped = strip_status_badges(ann_title, Some(&cfg));
        let raw_base = if !stripped.is_empty() {
            stripped
        } else {
            truncate_summary(st_sum, 36)
        };
        if !raw_base.is_empty() && needs_translation(&raw_base) {
            pending.push((conv.clone(), raw_base));
        }
    }

    let mut unique_bases = Vec::new();
    let mut seen = HashSet::new();
    for (_, b) in &pending {
        if seen.insert(b.clone()) {
            unique_bases.push(b.clone());
        }
    }
    let mut translations = HashMap::new();
    for chunk in unique_bases.chunks(15) {
        translations.extend(backend.translate_titles(chunk, &resolved_dir, true, 15));
    }

    let mut items = Vec::new();
    for (conv, raw_base) in pending {
        let Some(zh_title) = translations.get(&raw_base).map(|s| s.trim().to_string()) else {
            continue;
        };
        if zh_title.is_empty() || zh_title == raw_base {
            continue;
        }
        let cid = conv.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if cid.is_empty() {
            continue;
        }
        let cur_title = conv
            .get("annotations")
            .and_then(|a| a.get("title"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let own_run_state = conv
            .get("state")
            .and_then(|s| s.get("runState"))
            .and_then(|v| v.as_str())
            .unwrap_or("RUN_STATE_IDLE");
        let side_list = side_index.parent_to_sides.get(cid);
        let any_side_running = side_list
            .map(|list| {
                list.iter().any(|(sid, _)| {
                    side_index
                        .side_trajs
                        .get(sid)
                        .map(|t| is_running_state(trajectory_run_state(t)))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        let any_side_cancelling = side_list
            .map(|list| {
                list.iter().any(|(sid, _)| {
                    side_index
                        .side_trajs
                        .get(sid)
                        .map(|t| is_cancelling_state(trajectory_run_state(t)))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        let run_state = if is_running_state(own_run_state) || any_side_running {
            "RUN_STATE_RUNNING"
        } else if is_cancelling_state(own_run_state) || any_side_cancelling {
            "RUN_STATE_CANCELLING"
        } else {
            "RUN_STATE_IDLE"
        };
        let is_intr = !is_active_state(run_state)
            && (state.interrupted.contains_key(cid)
                || side_list
                    .map(|list| {
                        list.iter()
                            .any(|(sid, _)| state.interrupted.contains_key(sid))
                    })
                    .unwrap_or(false));
        let has_bg = bg_tasks_by_cid
            .get(cid)
            .map(|v| !v.is_empty())
            .unwrap_or(false)
            || side_list
                .map(|list| {
                    list.iter().any(|(sid, _)| {
                        bg_tasks_by_cid
                            .get(sid)
                            .map(|v| !v.is_empty())
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
        let desired = compose_title(&zh_title, run_state, is_intr, &cfg, has_bg);
        if desired == cur_title {
            continue;
        }
        match backend.rpc_conversation(
            "UpdateConversation",
            &json!({ "conversationId": cid, "annotations": { "title": desired } }),
            &addr,
            &csrf,
        ) {
            Ok(_) => {
                if desired != zh_title {
                    state.managed_titles.insert(
                        cid.to_string(),
                        json!({"had_custom_title": true, "badged_title_written": desired}),
                    );
                } else {
                    state.managed_titles.remove(cid);
                }
                items.push(json!({"id": cid, "from": raw_base, "to": zh_title}));
                let short: String = cid.chars().take(8).collect();
                log_msg(
                    &resolved_dir,
                    &format!("Translated {short}: {raw_base:?} -> {desired:?}"),
                );
            }
            Err(exc) => {
                let short: String = cid.chars().take(8).collect();
                log_msg(
                    &resolved_dir,
                    &format!("Failed translate UpdateConversation {short}: {exc}"),
                );
            }
        }
    }

    if !items.is_empty() {
        save_state(&resolved_dir, &state);
    }
    if let Ok(mut guard) = engine_cache().lock() {
        let entry = guard.entry(resolved_dir).or_default();
        entry.resolved_side_parents = cached_parents;
        entry.unresolved_side_probes = unresolved_probes;
        if !items.is_empty() {
            entry.last_snapshot = None;
        }
    }
    json!({
        "ok": true,
        "translated": items.len(),
        "scanned": convs.len(),
        "items": items,
    })
}

pub fn translate_all_titles(data_dir: Option<&Path>, max_pages: usize) -> Value {
    translate_all_titles_with(&RealLsBackend, data_dir, max_pages)
}

pub fn restore_all_managed_with(backend: &dyn LsBackend, data_dir: Option<&Path>) -> Value {
    let resolved_dir = get_data_dir(data_dir);
    let Some((addr, csrf)) = backend.find_language_server_info(false, Some(&resolved_dir)) else {
        return json!({ "ok": false, "error": "Language Server 未连接", "restored": 0 });
    };

    let mut restored = 0usize;
    let Some(_lock) = acquire_state_lock(&resolved_dir, 5.0) else {
        return json!({ "ok": false, "error": "状态文件锁繁忙", "restored": 0 });
    };
    let mut state = load_state(&resolved_dir);
    let cfg = state.config.clone();

    let intr_entries: Vec<(String, Value)> = state
        .interrupted
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (cid, info) in intr_entries {
        if let Some(sig) = info.get("sig").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            state.dismissed_interruptions.insert(cid, sig.to_string());
        }
    }

    let trajectories = backend.list_cascade_trajectories(&addr, &csrf);
    let (mut cached_parents, mut unresolved_probes) = engine_cache()
        .lock()
        .ok()
        .and_then(|c| {
            c.get(&resolved_dir)
                .map(|e| (e.resolved_side_parents.clone(), e.unresolved_side_probes.clone()))
        })
        .unwrap_or_default();
    let mut side_index = build_side_question_index_from_trajectories(
        trajectories.as_ref(),
        Some(&cached_parents),
    );
    let empty_tasks: HashMap<String, Vec<Value>> = HashMap::new();
    let empty_drafts: HashMap<String, String> = HashMap::new();
    resolve_unknown_side_parents(
        &mut side_index,
        backend,
        &addr,
        &csrf,
        None,
        true,
        &state,
        &empty_tasks,
        &empty_drafts,
        &mut cached_parents,
        &mut unresolved_probes,
    );

    let managed_pins_set: HashSet<String> = state.managed_pins.iter().cloned().collect();
    let mut targets: HashSet<String> = HashSet::new();
    targets.extend(managed_pins_set.iter().cloned());
    targets.extend(state.managed_titles.keys().cloned());
    for cid in state.interrupted.keys() {
        if let Some(pid) = side_index.side_to_parent.get(cid) {
            targets.insert(pid.clone());
        } else if !side_index.side_trajs.contains_key(cid) {
            targets.insert(cid.clone());
        }
    }
    targets.retain(|cid| {
        !side_index.side_trajs.contains_key(cid) && !side_index.side_to_parent.contains_key(cid)
    });

    for cid in targets {
        if let Ok(conv) = backend.rpc_conversation(
            "GetConversation",
            &json!({ "conversationId": cid }),
            &addr,
            &csrf,
        ) {
            let ann = conv.get("annotations");
            let mut patch = Map::new();
            let is_pinned = ann
                .and_then(|a| a.get("pinned"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if managed_pins_set.contains(&cid) && is_pinned {
                patch.insert("pinned".into(), json!(false));
            }
            let cur_title = ann
                .and_then(|a| a.get("title"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let clean = strip_status_badges(cur_title, Some(&cfg));
            if cur_title != clean && !clean.is_empty() {
                patch.insert("title".into(), json!(clean));
            }
            if !patch.is_empty()
                && backend
                    .rpc_conversation(
                        "UpdateConversation",
                        &json!({ "conversationId": cid, "annotations": patch }),
                        &addr,
                        &csrf,
                    )
                    .is_ok()
            {
                restored += 1;
            }
        }
    }

    state.managed_pins.clear();
    state.pin_watch.clear();
    state.managed_titles.clear();
    state.active_runs.clear();
    state.stop_grace.clear();
    state.interrupted.clear();
    state.pending_interrupt_check.clear();
    save_state(&resolved_dir, &state);
    if let Ok(mut guard) = engine_cache().lock() {
        let entry = guard.entry(resolved_dir).or_default();
        entry.resolved_side_parents = cached_parents;
        entry.unresolved_side_probes = unresolved_probes;
        entry.last_snapshot = None;
    }
    json!({ "ok": true, "restored": restored })
}

pub fn restore_all_managed(data_dir: Option<&Path>) -> Value {
    restore_all_managed_with(&RealLsBackend, data_dir)
}

fn hook_noop_response(hook_event: &str) -> Value {
    if hook_event == "Stop" {
        json!({ "decision": "allow" })
    } else if hook_event == "PreInvocation" {
        json!({ "injectSteps": [], "terminationBehavior": "" })
    } else {
        json!({ "injectSteps": [] })
    }
}

pub fn process_hook_event(
    data_dir: Option<&Path>,
    hook_event: &str,
    cid: Option<&str>,
    termination_reason: &str,
    error: &str,
    fully_idle: Option<&Value>,
) -> Value {
    let resolved_dir = get_data_dir(data_dir);
    let mut hint_mode: Option<&str> = None;
    let mut stop_info: Option<StopInfo> = None;

    if hook_event == "SessionStart" || hook_event == "PreInvocation" {
        hint_mode = Some("running");
    } else if hook_event == "Stop" {
        hint_mode = Some("stopping");
        let info = StopInfo {
            termination_reason: termination_reason.to_string(),
            error: error.to_string(),
        };
        let short: String = cid.unwrap_or("").chars().take(8).collect();
        let err_short: String = info.error.chars().take(160).collect();
        log_msg(
            &resolved_dir,
            &format!(
                "Hook Stop {short}: reason={} fullyIdle={} error={}",
                if info.termination_reason.is_empty() {
                    "-"
                } else {
                    &info.termination_reason
                },
                fully_idle
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "None".to_string()),
                if err_short.is_empty() { "-" } else { &err_short }
            ),
        );
        stop_info = Some(info);
    }

    sync_all(
        Some(&resolved_dir),
        cid.filter(|s| !s.is_empty()),
        hint_mode,
        cid.map(|s| !s.is_empty()).unwrap_or(false),
        stop_info.as_ref(),
        false,
    )
}

fn spawn_detached_hook_worker(event_payload: &Value) -> bool {
    let Ok(exe) = env::current_exe() else {
        return false;
    };
    let encoded = serde_json::to_string(event_payload).unwrap_or_else(|_| "{}".to_string());
    let mut cmd = Command::new(exe);
    cmd.args(["--bg-event", &encoded])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0000_0008 | 0x0800_0000 | 0x0000_0200);
    }
    cmd.spawn().is_ok()
}

pub fn run_hook(explicit_data_dir: Option<&Path>) {
    let data_dir = get_data_dir(explicit_data_dir);
    let mut raw = String::new();
    let _ = std::io::stdin().read_to_string(&mut raw);

    let mut hook_event = String::new();
    let mut cid = env::var("ANTIGRAVITY_CONVERSATION_ID")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut payload = Value::Null;

    if !raw.trim().is_empty() {
        match serde_json::from_str::<Value>(&raw) {
            Ok(v) => {
                if let Some(ev) = v.get("hookEventName").and_then(|x| x.as_str()) {
                    hook_event = ev.to_string();
                }
                if let Some(c) = v
                    .get("conversationId")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
                {
                    cid = Some(c.to_string());
                }
                payload = v;
            }
            Err(exc) => {
                log_msg(&data_dir, &format!("Hook stdin parse error: {exc}"));
            }
        }
    }

    let event_payload = json!({
        "event": hook_event,
        "cid": cid.as_deref().unwrap_or(""),
        "termination_reason": payload.get("terminationReason").and_then(|v| v.as_str()).unwrap_or(""),
        "error": payload.get("error").and_then(|v| v.as_str()).unwrap_or(""),
        "fully_idle": payload.get("fullyIdle").cloned().unwrap_or(Value::Null),
        "data_dir": data_dir.to_string_lossy(),
    });

    if env::var("CONVERSATION_MONITOR_SYNC_HOOK").as_deref() == Ok("1") {
        process_hook_event(
            Some(&data_dir),
            &hook_event,
            cid.as_deref(),
            event_payload["termination_reason"].as_str().unwrap_or(""),
            event_payload["error"].as_str().unwrap_or(""),
            event_payload.get("fully_idle"),
        );
    } else if !send_hook_wakeup(&data_dir, &event_payload, 0.15) {
        spawn_detached_hook_worker(&event_payload);
    }

    println!("{}", hook_noop_response(&hook_event));
    // Ensure translated CJK output helper symbols stay cleanly referenced in release
    let _ = has_cjk("");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::save_notify_port;
    use std::cell::RefCell;
    use std::fs;
    use std::net::UdpSocket;
    use std::thread;

    struct MockBackend {
        conv_db: RefCell<HashMap<String, Value>>,
        queued_by_cid: RefCell<HashMap<String, Vec<Value>>>,
        bg_tasks_by_cid: RefCell<HashMap<String, Vec<Value>>>,
        parent_refs_by_cid: RefCell<HashMap<String, Vec<Value>>>,
        traj_db: RefCell<HashMap<String, Value>>,
        use_fast_trajectories: RefCell<bool>,
        list_calls: RefCell<usize>,
        stream_calls: RefCell<usize>,
        fail_updates: RefCell<bool>,
        translations: RefCell<HashMap<String, String>>,
    }

    impl MockBackend {
        fn new(cid: &str, untitled_cid: &str, child_cid: &str) -> Self {
            let mut conv_db = HashMap::new();
            conv_db.insert(
                cid.into(),
                json!({
                    "id": cid,
                    "metadata": {"createTime": "2026-11-29T09:00:00Z", "rootConversationId": cid},
                    "annotations": {"title": "测试任务", "pinned": false},
                    "state": {"runState": "RUN_STATE_IDLE", "summary": "测试任务", "updateTime": "2026-11-29T09:00:00Z"},
                }),
            );
            conv_db.insert(
                untitled_cid.into(),
                json!({
                    "id": untitled_cid,
                    "metadata": {"createTime": "2026-11-29T09:00:00Z", "rootConversationId": untitled_cid},
                    "annotations": {"title": "", "pinned": false},
                    "state": {"runState": "RUN_STATE_IDLE", "summary": "自动摘要标题", "updateTime": "2026-11-29T09:00:00Z"},
                }),
            );
            conv_db.insert(
                child_cid.into(),
                json!({
                    "id": child_cid,
                    "metadata": {"createTime": "2026-11-29T09:00:00Z", "parentConversationId": cid, "rootConversationId": cid},
                    "annotations": {"title": "子代理任务", "pinned": false},
                    "state": {"runState": "RUN_STATE_RUNNING", "summary": "子代理", "updateTime": "2026-11-29T09:00:00Z"},
                }),
            );
            let mut translations = HashMap::new();
            translations.insert("Fix Login Bug".into(), "修复登录 Bug".into());
            translations.insert("Add Dark Mode".into(), "添加深色模式".into());
            Self {
                conv_db: RefCell::new(conv_db),
                queued_by_cid: RefCell::new(HashMap::new()),
                bg_tasks_by_cid: RefCell::new(HashMap::new()),
                parent_refs_by_cid: RefCell::new(HashMap::new()),
                traj_db: RefCell::new(HashMap::new()),
                use_fast_trajectories: RefCell::new(false),
                list_calls: RefCell::new(0),
                stream_calls: RefCell::new(0),
                fail_updates: RefCell::new(false),
                translations: RefCell::new(translations),
            }
        }
    }

    impl LsBackend for MockBackend {
        fn find_language_server_info(
            &self,
            _force_refresh: bool,
            _data_dir: Option<&Path>,
        ) -> Option<(String, String)> {
            Some(("127.0.0.1:9999".into(), "fake-csrf".into()))
        }

        fn rpc_conversation(
            &self,
            method: &str,
            payload: &Value,
            _addr: &str,
            _csrf: &str,
        ) -> Result<Value, RpcError> {
            let cid = payload
                .get("conversationId")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if method == "GetConversation" {
                return self
                    .conv_db
                    .borrow()
                    .get(cid)
                    .cloned()
                    .ok_or_else(|| RpcError::Http(404, "not found".into()));
            }
            if method == "UpdateConversation" {
                if *self.fail_updates.borrow() {
                    return Err(RpcError::Transport("simulated rpc failure".into()));
                }
                let mut db = self.conv_db.borrow_mut();
                let conv = db
                    .get_mut(cid)
                    .ok_or_else(|| RpcError::Http(404, "not found".into()))?;
                if let Some(patch) = payload.get("annotations").and_then(|v| v.as_object()) {
                    if let Some(ann) = conv.get_mut("annotations").and_then(|v| v.as_object_mut()) {
                        for (k, v) in patch {
                            ann.insert(k.clone(), v.clone());
                        }
                    }
                }
                return Ok(conv.clone());
            }
            Ok(json!({}))
        }

        fn list_all_conversations(
            &self,
            _addr: &str,
            _csrf: &str,
            _page_size: usize,
            _max_pages: usize,
        ) -> Result<Vec<Value>, RpcError> {
            *self.list_calls.borrow_mut() += 1;
            Ok(self.conv_db.borrow().values().cloned().collect())
        }

        fn list_background_tasks(&self, _addr: &str, _csrf: &str) -> HashMap<String, Vec<Value>> {
            self.bg_tasks_by_cid
                .borrow()
                .iter()
                .filter(|(_, v)| !v.is_empty())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        }

        fn list_cascade_trajectories(
            &self,
            _addr: &str,
            _csrf: &str,
        ) -> Option<HashMap<String, Value>> {
            let db = self.conv_db.borrow();
            let trajs = self.traj_db.borrow();
            let fast = *self.use_fast_trajectories.borrow();
            let mut res = HashMap::new();
            for (cid, conv) in db.iter() {
                let extra = trajs.get(cid);
                let mut ann = conv
                    .get("annotations")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                if let Some(ex_ann) = extra.and_then(|e| e.get("annotations")).and_then(|v| v.as_object()) {
                    for (k, v) in ex_ann {
                        ann.insert(k.clone(), v.clone());
                    }
                }
                let mut obj = Map::new();
                obj.insert("trajectoryMetadata".into(), conv.get("metadata").cloned().unwrap_or(json!({})));
                obj.insert("annotations".into(), Value::Object(ann));
                obj.insert(
                    "lastUserInputTime".into(),
                    extra
                        .and_then(|e| e.get("lastUserInputTime"))
                        .cloned()
                        .unwrap_or_else(|| json!("2026-11-29T09:00:00Z")),
                );
                obj.insert(
                    "lastUserInputStepIndex".into(),
                    extra
                        .and_then(|e| e.get("lastUserInputStepIndex"))
                        .cloned()
                        .unwrap_or_else(|| json!(1)),
                );
                obj.insert(
                    "lastModifiedTime".into(),
                    conv.get("state")
                        .and_then(|s| s.get("updateTime"))
                        .cloned()
                        .unwrap_or_else(|| json!("2026-11-29T09:00:00Z")),
                );
                if fast {
                    let rs = conv
                        .get("state")
                        .and_then(|s| s.get("runState"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("RUN_STATE_IDLE");
                    obj.insert(
                        "status".into(),
                        json!(if rs == "RUN_STATE_RUNNING" {
                            "CASCADE_RUN_STATUS_RUNNING"
                        } else {
                            "CASCADE_RUN_STATUS_IDLE"
                        }),
                    );
                    obj.insert(
                        "summary".into(),
                        conv.get("state").and_then(|s| s.get("summary")).cloned().unwrap_or(json!("")),
                    );
                    obj.insert("stepCount".into(), json!(12));
                    obj.insert("createdTime".into(), json!("2026-11-29T09:00:00Z"));
                    obj.insert("trajectoryType".into(), json!("CORTEX_TRAJECTORY_TYPE_CASCADE"));
                }
                res.insert(cid.clone(), Value::Object(obj));
            }
            if fast {
                res.insert(
                    "side-btw-0001".into(),
                    json!({
                        "status": "CASCADE_RUN_STATUS_RUNNING",
                        "summary": "btw question",
                        "lastModifiedTime": "2026-11-29T09:10:00Z",
                        "annotations": {},
                        "trajectoryMetadata": {"rootConversationId": "side-btw-0001"},
                        "trajectoryType": "CORTEX_TRAJECTORY_TYPE_SIDE_QUESTION",
                    }),
                );
            }
            for (tid, extra) in trajs.iter() {
                if !res.contains_key(tid) {
                    res.insert(tid.clone(), extra.clone());
                }
            }
            Some(res)
        }

        fn stream_agent_state_snapshot(&self, cid: &str, _addr: &str, _csrf: &str) -> Value {
            *self.stream_calls.borrow_mut() += 1;
            let list = self
                .queued_by_cid
                .borrow()
                .get(cid)
                .cloned()
                .unwrap_or_default();
            let prefs = self
                .parent_refs_by_cid
                .borrow()
                .get(cid)
                .cloned()
                .unwrap_or_default();
            json!({
                "mainTrajectoryUpdate": { "parentReferences": prefs },
                "pendingAgentMessagesUpdate": { "pendingAgentMessages": list }
            })
        }

        fn translate_titles(
            &self,
            titles: &[String],
            _data_dir: &Path,
            _allow_network: bool,
            _max_batch: usize,
        ) -> HashMap<String, String> {
            let map = self.translations.borrow();
            let mut out = HashMap::new();
            for t in titles {
                if let Some(v) = map.get(t) {
                    out.insert(t.clone(), v.clone());
                }
            }
            out
        }
    }

    struct Fixture {
        tmp_dir: PathBuf,
        data_dir: PathBuf,
        transcript_path: PathBuf,
        app_storage_path: PathBuf,
        env: EngineEnv,
        cid: &'static str,
        untitled_cid: &'static str,
        child_cid: &'static str,
        backend: MockBackend,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let tmp_dir = env::temp_dir().join(format!("cm_eng_{tag}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&tmp_dir);
            let app_root = tmp_dir.join("app");
            let data_dir = tmp_dir.join("data");
            fs::create_dir_all(&data_dir).unwrap();
            let cid = "11111111-2222-3333-4444-555555555555";
            let untitled_cid = "22222222-2222-3333-4444-555555555555";
            let child_cid = "99999999-2222-3333-4444-555555555555";
            let logs_dir = app_root.join("brain").join(cid).join(".system_generated").join("logs");
            fs::create_dir_all(&logs_dir).unwrap();
            let transcript_path = logs_dir.join("transcript.jsonl");
            let app_storage_path = tmp_dir.join("app_storage.json");
            let env = EngineEnv {
                app_data_roots: vec![app_root],
                app_storage_paths: vec![app_storage_path.clone()],
            };
            Self {
                tmp_dir,
                data_dir,
                transcript_path,
                app_storage_path,
                env,
                cid,
                untitled_cid,
                child_cid,
                backend: MockBackend::new(cid, untitled_cid, child_cid),
            }
        }

        fn set_run_state(&self, cid: &str, rs: &str) {
            let mut db = self.backend.conv_db.borrow_mut();
            db.get_mut(cid).unwrap()["state"]["runState"] = json!(rs);
        }

        fn set_summary(&self, cid: &str, sum: &str) {
            let mut db = self.backend.conv_db.borrow_mut();
            db.get_mut(cid).unwrap()["state"]["summary"] = json!(sum);
        }

        fn title(&self, cid: &str) -> String {
            self.backend.conv_db.borrow()[cid]["annotations"]["title"]
                .as_str()
                .unwrap()
                .to_string()
        }

        fn pinned(&self, cid: &str) -> bool {
            self.backend.conv_db.borrow()[cid]["annotations"]["pinned"]
                .as_bool()
                .unwrap()
        }

        fn write_transcript(&self, entry: Value) {
            fs::write(&self.transcript_path, format!("{entry}\n")).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            reset_runtime_cache(Some(&self.data_dir));
            let _ = fs::remove_dir_all(&self.tmp_dir);
        }
    }

    #[test]
    fn test_running_interrupted_resume_and_clear_lifecycle() {
        let f = Fixture::new("lifecycle");
        f.set_run_state(f.cid, "RUN_STATE_RUNNING");
        sync_all_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            Some(f.cid),
            Some("running"),
            true,
            None,
            false,
        );
        assert!(f.pinned(f.cid));
        assert_eq!(f.title(f.cid), "🟢 测试任务");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(!f.pinned(f.child_cid));
        assert_eq!(f.title(f.child_cid), "子代理任务");

        f.set_run_state(f.cid, "RUN_STATE_IDLE");
        f.write_transcript(json!({
            "step_index": 10, "type": "ERROR_MESSAGE", "status": "DONE",
            "error": "RESOURCE_EXHAUSTED: quota exceeded", "created_at": "2026-11-29T09:01:00Z"
        }));
        let stop_quota = StopInfo {
            termination_reason: "ERROR".into(),
            error: "RESOURCE_EXHAUSTED: quota exceeded".into(),
        };
        sync_all_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            Some(f.cid),
            Some("stopping"),
            true,
            Some(&stop_quota),
            false,
        );
        assert!(f.pinned(f.cid));
        assert_eq!(f.title(f.cid), "🟡 测试任务");

        update_config_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            ConfigPatch {
                interrupted_badge_pos: Some("right".into()),
                ..Default::default()
            },
        );
        assert_eq!(f.title(f.cid), "测试任务 🟡");

        f.set_run_state(f.cid, "RUN_STATE_RUNNING");
        sync_all_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            Some(f.cid),
            Some("running"),
            true,
            None,
            false,
        );
        assert!(f.pinned(f.cid));
        assert_eq!(f.title(f.cid), "🟢 测试任务");

        f.set_run_state(f.cid, "RUN_STATE_IDLE");
        f.write_transcript(json!({
            "step_index": 11, "type": "PLANNER_RESPONSE", "status": "DONE",
            "content": "done", "created_at": "2026-11-29T09:02:00Z"
        }));
        let stop_ok = StopInfo {
            termination_reason: "NO_TOOL_CALL".into(),
            error: String::new(),
        };
        sync_all_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            Some(f.cid),
            Some("stopping"),
            true,
            Some(&stop_ok),
            false,
        );
        assert!(f.pinned(f.cid));
        assert_eq!(f.title(f.cid), "测试任务");

        f.backend.traj_db.borrow_mut().insert(
            f.cid.into(),
            json!({"annotations": {"lastUserViewTime": "2026-11-29T09:02:30Z"}}),
        );
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(f.pinned(f.cid));
        f.backend.traj_db.borrow_mut().insert(
            f.untitled_cid.into(),
            json!({"annotations": {"lastUserViewTime": "2026-11-29T09:02:45Z"}}),
        );
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(!f.pinned(f.cid));

        f.write_transcript(json!({
            "step_index": 12, "type": "ERROR_MESSAGE", "status": "DONE",
            "error": "stream reading error: unexpected EOF", "created_at": "2026-11-29T09:03:00Z"
        }));
        let stop_net = StopInfo {
            termination_reason: "ERROR".into(),
            error: "stream reading error: unexpected EOF".into(),
        };
        sync_all_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            Some(f.cid),
            Some("stopping"),
            true,
            Some(&stop_net),
            false,
        );
        assert_eq!(f.title(f.cid), "测试任务 🟡");
        clear_interrupted_with(&f.backend, &f.env, Some(&f.data_dir), Some(f.cid));
        assert_eq!(f.title(f.cid), "测试任务");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(f.title(f.cid), "测试任务");
    }

    #[test]
    fn test_cancelling_untitled_auto_translate_and_legacy_config() {
        let f = Fixture::new("misc");
        f.set_run_state(f.cid, "RUN_STATE_CANCELLING");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(!f.pinned(f.cid));
        assert_eq!(f.title(f.cid), "测试任务");

        f.set_run_state(f.untitled_cid, "RUN_STATE_RUNNING");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(f.title(f.untitled_cid), "🟢 自动摘要标题");
        f.set_summary(f.untitled_cid, "");
        f.set_run_state(f.untitled_cid, "RUN_STATE_IDLE");
        let stop_q = StopInfo {
            termination_reason: "ERROR".into(),
            error: "HTTP 429 quota".into(),
        };
        sync_all_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            Some(f.untitled_cid),
            Some("stopping"),
            true,
            Some(&stop_q),
            false,
        );
        assert_eq!(f.title(f.untitled_cid), "🟡 自动摘要标题");
        restore_all_managed_with(&f.backend, Some(&f.data_dir));
        assert_eq!(f.title(f.untitled_cid), "自动摘要标题");

        let en_cid = "33333333-2222-3333-4444-555555555555";
        f.backend.conv_db.borrow_mut().insert(
            en_cid.into(),
            json!({
                "id": en_cid,
                "metadata": {"createTime": "2026-11-29T09:00:00Z", "rootConversationId": en_cid},
                "annotations": {"title": "Fix Login Bug", "pinned": false},
                "state": {"runState": "RUN_STATE_RUNNING", "summary": "Fix Login Bug", "updateTime": "2026-11-29T09:00:00Z"},
            }),
        );
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(f.title(en_cid), "🟢 修复登录 Bug");
        assert!(f.pinned(en_cid));
        f.set_run_state(en_cid, "RUN_STATE_IDLE");
        f.set_summary(en_cid, "");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(f.title(en_cid), "修复登录 Bug");

        let en_cid2 = "44444444-2222-3333-4444-555555555555";
        f.backend.conv_db.borrow_mut().insert(
            en_cid2.into(),
            json!({
                "id": en_cid2,
                "metadata": {"createTime": "2026-11-29T09:05:00Z", "rootConversationId": en_cid2},
                "annotations": {"title": "Add Dark Mode", "pinned": true},
                "state": {"runState": "RUN_STATE_IDLE", "summary": "Add Dark Mode", "updateTime": "2026-11-29T09:05:00Z"},
            }),
        );
        update_config_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            ConfigPatch {
                auto_translate: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(f.title(en_cid2), "Add Dark Mode");
        f.backend.bg_tasks_by_cid.borrow_mut().insert(
            en_cid2.into(),
            vec![json!({"taskId": "t1", "toolName": "run_command", "summary": "build", "isDaemon": false})],
        );
        let tr_res = translate_all_titles_with(&f.backend, Some(&f.data_dir), 4);
        assert_eq!(tr_res["ok"], json!(true));
        assert_eq!(tr_res["translated"], json!(1));
        assert_eq!(f.title(en_cid2), "🔵 添加深色模式");
        assert!(f.pinned(en_cid2));
    }

    #[test]
    fn test_queued_drafts_bg_tasks_and_unpin_rules() {
        let f = Fixture::new("qd_bg");
        f.backend.queued_by_cid.borrow_mut().insert(
            f.cid.into(),
            vec![json!({"id": "q1", "sender": "user", "stepPayload": "x"})],
        );
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(f.title(f.cid), "🟡 测试任务");
        clear_interrupted_with(&f.backend, &f.env, Some(&f.data_dir), Some(f.cid));
        assert_eq!(f.title(f.cid), "测试任务");
        f.backend
            .queued_by_cid
            .borrow_mut()
            .get_mut(f.cid)
            .unwrap()
            .push(json!({"id": "q2", "sender": "user", "stepPayload": "y"}));
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(f.title(f.cid), "🟡 测试任务");
        f.backend.queued_by_cid.borrow_mut().insert(f.cid.into(), vec![]);
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(f.title(f.cid), "测试任务");

        let drafts = json!({
            f.cid: {
                "editorStateJson": {"root": {"type": "root", "children": [{"type": "paragraph", "children": [{"type": "text", "text": "未发送草稿"}]}]}},
                "media": []
            }
        });
        fs::write(
            &f.app_storage_path,
            json!({"conversation-input-drafts": drafts.to_string()}).to_string(),
        )
        .unwrap();
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(f.title(f.cid), "🟡 测试任务");
        fs::write(
            &f.app_storage_path,
            json!({"conversation-input-drafts": "{}"}).to_string(),
        )
        .unwrap();
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(f.title(f.cid), "测试任务");
    }

    #[test]
    fn test_fast_trajectory_path_skips_list_and_disk_writes() {
        let f = Fixture::new("fast_traj");
        *f.backend.use_fast_trajectories.borrow_mut() = true;
        reset_runtime_cache(Some(&f.data_dir));
        let res1 = sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(res1["ok"], json!(true));
        assert_eq!(*f.backend.list_calls.borrow(), 0);
        // 2 main convs + 1 initial parentReferences probe for orphan side-btw-0001 (cached None afterwards).
        assert_eq!(*f.backend.stream_calls.borrow(), 3);
        let snap1 = get_cached_snapshot(&f.data_dir, 15.0).unwrap();
        assert_eq!(snap1["conversations"].as_array().unwrap().len(), 2);

        let state_path = f.data_dir.join("state.json");
        let mtime1 = fs::metadata(&state_path).unwrap().modified().unwrap();
        *f.backend.stream_calls.borrow_mut() = 0;
        let res2 = sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(res2["ok"], json!(true));
        assert_eq!(*f.backend.list_calls.borrow(), 0);
        assert_eq!(*f.backend.stream_calls.borrow(), 0);
        assert_eq!(fs::metadata(&state_path).unwrap().modified().unwrap(), mtime1);
    }

    #[test]
    fn test_udp_hook_wakeup_roundtrip() {
        let f = Fixture::new("udp");
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let port = sock.local_addr().unwrap().port();
        save_notify_port(&f.data_dir, port);

        let handle = thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let (n, addr) = sock.recv_from(&mut buf).unwrap();
            let parsed: Value = serde_json::from_slice(&buf[..n]).unwrap();
            sock.send_to(b"ok", addr).unwrap();
            parsed
        });

        let ok = send_hook_wakeup(
            &f.data_dir,
            &json!({"event": "PreInvocation", "cid": f.cid}),
            1.0,
        );
        assert!(ok);
        let rec = handle.join().unwrap();
        assert_eq!(rec["cid"], json!(f.cid));
    }

    #[test]
    fn test_side_question_btw_rollup_unpin_clear_translate_and_restore() {
        let f = Fixture::new("btw_rollup");
        *f.backend.use_fast_trajectories.borrow_mut() = true;
        let side_linked = "aaaa1111-2222-3333-4444-555555555555";
        let side_orphan = "bbbb1111-2222-3333-4444-555555555555";
        let en_parent = "cccc1111-2222-3333-4444-555555555555";

        f.backend.conv_db.borrow_mut().insert(
            en_parent.into(),
            json!({
                "id": en_parent,
                "metadata": {"createTime": "2026-11-29T09:00:00Z", "rootConversationId": en_parent},
                "annotations": {
                    "title": "Fix Login Bug",
                    "pinned": false,
                    "sideQuestionCascadeIds": [side_linked],
                    "sideQuestionTitles": { side_linked: "Novel Download" }
                },
                "state": {"runState": "RUN_STATE_IDLE", "summary": "Fix Login Bug", "updateTime": "2026-11-29T09:00:00Z"},
            }),
        );
        f.backend.traj_db.borrow_mut().insert(
            side_linked.into(),
            json!({
                "status": "CASCADE_RUN_STATUS_RUNNING",
                "summary": "Novel Download",
                "lastUserInputTime": "2026-11-29T09:05:00Z",
                "lastModifiedTime": "2026-11-29T09:05:10Z",
                "annotations": {},
                "trajectoryMetadata": {"rootConversationId": side_linked},
                "trajectoryType": "CORTEX_TRAJECTORY_TYPE_SIDE_QUESTION",
            }),
        );

        // Disable auto_translate temporarily to inspect raw 🟢 badge, then enable for translate test.
        let mut init_cfg = MonitorConfig::default();
        init_cfg.auto_translate = false;
        let mut init_st = load_state(&f.data_dir);
        init_st.config = init_cfg;
        save_state(&f.data_dir, &init_st);

        // Hook event arriving with hint_cid = side_linked (fast_only=true).
        sync_all_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            Some(side_linked),
            Some("running"),
            true,
            None,
            false,
        );
        assert!(f.pinned(en_parent));
        assert_eq!(f.title(en_parent), "🟢 Fix Login Bug");

        let snap_run = get_snapshot_with(&f.backend, Some(&f.data_dir));
        assert_eq!(snap_run["counts"]["running"], json!(1));
        assert_eq!(snap_run["counts"]["sideRunning"], json!(1));
        let p_row = snap_run["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == json!(en_parent))
            .unwrap()
            .clone();
        assert_eq!(p_row["runState"], json!("RUN_STATE_RUNNING"));
        assert_eq!(p_row["mainRunState"], json!("RUN_STATE_IDLE"));
        assert_eq!(p_row["hasRunningSideQuestion"], json!(true));
        assert_eq!(p_row["sideQuestionCount"], json!(1));
        assert_eq!(p_row["sideQuestions"][0]["title"], json!("Novel Download"));

        // Translate parent title while /btw is running -> preserves 🟢 badge.
        let tr = translate_all_titles_with(&f.backend, Some(&f.data_dir), 15);
        assert_eq!(tr["ok"], json!(true));
        assert_eq!(tr["translated"], json!(1));
        assert_eq!(f.title(en_parent), "🟢 修复登录 Bug");

        // Running /btw with background task -> 🟢🔵 badge + side task rolled up.
        f.backend.bg_tasks_by_cid.borrow_mut().insert(
            side_linked.into(),
            vec![json!({"toolName": "run_command", "summary": "cargo test", "isDaemon": false})],
        );
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(f.title(en_parent), "🟢🔵 修复登录 Bug");
        f.backend.bg_tasks_by_cid.borrow_mut().remove(side_linked);

        // Side finishes with quota error in its own transcript -> 🟡 + unpinned? Wait: pin stays until viewed or stays unpinned on error!
        f.backend.traj_db.borrow_mut().get_mut(side_linked).unwrap()["status"] =
            json!("CASCADE_RUN_STATUS_IDLE");
        let side_logs = f
            .tmp_dir
            .join("app")
            .join("brain")
            .join(side_linked)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&side_logs).unwrap();
        fs::write(
            side_logs.join("transcript.jsonl"),
            format!(
                "{}\n",
                json!({
                    "step_index": 2,
                    "type": "ERROR_MESSAGE",
                    "status": "DONE",
                    "error": "RESOURCE_EXHAUSTED: quota exceeded",
                    "created_at": "2026-11-29T09:06:00Z"
                })
            ),
        )
        .unwrap();
        sync_all_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            Some(side_linked),
            Some("stopping"),
            false,
            None,
            false,
        );
        assert_eq!(f.title(en_parent), "🟡 修复登录 Bug");
        assert!(f.pinned(en_parent));
        let snap_err = get_cached_snapshot(&f.data_dir, 15.0).unwrap();
        assert_eq!(snap_err["counts"]["sideInterrupted"], json!(1));
        let p_err = snap_err["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == json!(en_parent))
            .unwrap();
        assert_eq!(p_err["interrupted"], json!(true));
        assert_eq!(p_err["hasInterruptedSideQuestion"], json!(true));
        assert!(p_err["interruptedDetail"].as_str().unwrap().contains("Novel Download"));

        // Clear parent interruption clears side interruption as well.
        clear_interrupted_with(&f.backend, &f.env, Some(&f.data_dir), Some(en_parent));
        assert_eq!(f.title(en_parent), "修复登录 Bug");

        // Orphan /btw (no sideQuestionCascadeIds on f.cid), linked via parentReferences fallback + sideQuestionView draft.
        f.backend.traj_db.borrow_mut().insert(
            side_orphan.into(),
            json!({
                "status": "CASCADE_RUN_STATUS_RUNNING",
                "summary": "Orphan Side Task",
                "lastUserInputTime": "2026-11-29T09:07:00Z",
                "lastModifiedTime": "2026-11-29T09:07:05Z",
                "annotations": {},
                "trajectoryMetadata": {"rootConversationId": side_orphan},
                "trajectoryType": "CORTEX_TRAJECTORY_TYPE_SIDE_QUESTION",
            }),
        );
        f.backend.parent_refs_by_cid.borrow_mut().insert(
            side_orphan.into(),
            vec![json!({"conversationId": f.cid, "referenceType": "CORTEX_TRAJECTORY_REFERENCE_TYPE_FORK"})],
        );
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(f.pinned(f.cid));
        assert_eq!(f.title(f.cid), "🟢 测试任务");

        // Finish orphan cleanly: first view parent while idle (stays pinned), then switch away (auto-unpins).
        f.backend.traj_db.borrow_mut().get_mut(side_orphan).unwrap()["status"] =
            json!("CASCADE_RUN_STATUS_IDLE");
        f.backend.conv_db.borrow_mut().get_mut(f.cid).unwrap()["annotations"]["lastUserViewTime"] =
            json!("2026-11-29T09:07:30Z");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(f.pinned(f.cid));
        f.backend.conv_db.borrow_mut().get_mut(f.untitled_cid).unwrap()["annotations"]["lastUserViewTime"] =
            json!("2026-11-29T09:07:45Z");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(!f.pinned(f.cid));
        assert_eq!(f.title(f.cid), "测试任务");

        let drafts = json!({
            format!("sideQuestionView-{side_orphan}"): {
                "editorStateJson": {"root": {"type": "root", "children": [{"type": "paragraph", "children": [{"type": "text", "text": "side draft"}]}]}},
                "media": []
            }
        });
        fs::write(
            &f.app_storage_path,
            json!({"conversation-input-drafts": drafts.to_string()}).to_string(),
        )
        .unwrap();
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(f.title(f.cid), "🟡 测试任务");

        // Re-running orphan clears 🟡 -> 🟢, and restore_all cleanly restores parent without 404 on side CIDs.
        f.backend.traj_db.borrow_mut().get_mut(side_orphan).unwrap()["status"] =
            json!("CASCADE_RUN_STATUS_RUNNING");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(f.pinned(f.cid));
        assert_eq!(f.title(f.cid), "🟢 测试任务");

        let rest = restore_all_managed_with(&f.backend, Some(&f.data_dir));
        assert_eq!(rest["ok"], json!(true));
        assert!(!f.pinned(f.cid));
        assert_eq!(f.title(f.cid), "测试任务");
    }

    #[test]
    fn test_btw_view_time_does_not_unpin_parent_and_side_input_bumps_pin() {
        let f = Fixture::new("btw_view_h1_m5");
        *f.backend.use_fast_trajectories.borrow_mut() = true;
        let side_a = "dddd1111-2222-3333-4444-555555555555";
        let side_b = "eeee1111-2222-3333-4444-555555555555";

        f.backend.conv_db.borrow_mut().get_mut(f.cid).unwrap()["annotations"]["sideQuestionCascadeIds"] =
            json!([side_a, side_b]);
        f.backend.conv_db.borrow_mut().get_mut(f.cid).unwrap()["annotations"]["lastUserViewTime"] =
            json!("2026-11-29T09:10:00Z");
        f.backend.traj_db.borrow_mut().insert(
            side_a.into(),
            json!({
                "status": "CASCADE_RUN_STATUS_RUNNING",
                "summary": "Side A",
                "lastUserInputTime": "2026-11-29T09:10:05Z",
                "lastModifiedTime": "2026-11-29T09:10:10Z",
                "annotations": {"lastUserViewTime": "2026-11-29T09:10:05Z"},
                "trajectoryMetadata": {"rootConversationId": side_a},
                "trajectoryType": "CORTEX_TRAJECTORY_TYPE_SIDE_QUESTION",
            }),
        );
        f.backend.traj_db.borrow_mut().insert(
            side_b.into(),
            json!({
                "status": "CASCADE_RUN_STATUS_IDLE",
                "summary": "Side B",
                "lastUserInputTime": "2026-11-29T09:05:00Z",
                "lastModifiedTime": "2026-11-29T09:05:10Z",
                "annotations": {},
                "trajectoryMetadata": {"rootConversationId": side_b},
                "trajectoryType": "CORTEX_TRAJECTORY_TYPE_SIDE_QUESTION",
            }),
        );
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(f.pinned(f.cid));

        // Side A finishes; user views Side A (newer than parent's own view time).
        // [H1] Viewing Side A MUST NOT count as viewing another conversation and MUST NOT unpin parent!
        f.backend.traj_db.borrow_mut().get_mut(side_a).unwrap()["status"] =
            json!("CASCADE_RUN_STATUS_IDLE");
        f.backend.traj_db.borrow_mut().get_mut(side_a).unwrap()["annotations"]["lastUserViewTime"] =
            json!("2026-11-29T09:11:00Z");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(f.pinned(f.cid), "viewing /btw side question must not unpin parent");

        // Next sync with Side A viewed even later still keeps parent pinned.
        f.backend.traj_db.borrow_mut().get_mut(side_a).unwrap()["annotations"]["lastUserViewTime"] =
            json!("2026-11-29T09:12:00Z");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(f.pinned(f.cid));

        // [M5] User sends a follow-up in Side B (09:09:00 < Side A's 09:10:05, so eff_input_ts didn't increase,
        // ONLY side_inputs[side_b] increased!) and switches to untitled_cid -> MUST keep parent pinned!
        f.backend.traj_db.borrow_mut().get_mut(side_b).unwrap()["lastUserInputTime"] =
            json!("2026-11-29T09:09:00Z");
        f.backend.conv_db.borrow_mut().get_mut(f.untitled_cid).unwrap()["annotations"]["lastUserViewTime"] =
            json!("2026-11-29T09:13:00Z");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(f.pinned(f.cid), "per-side input bump must hold parent pin");
    }

    #[test]
    fn test_regressions_h2_h4_m7_c1_m6() {
        let f = Fixture::new("regressions");
        *f.backend.use_fast_trajectories.borrow_mut() = true;

        // [H2] Orphan /btw whose first probe returned empty parentReferences recovers on next hook/force_full!
        let side_late = "ffff1111-2222-3333-4444-555555555555";
        f.backend.traj_db.borrow_mut().insert(
            side_late.into(),
            json!({
                "status": "CASCADE_RUN_STATUS_RUNNING",
                "summary": "Late Parent Ref",
                "lastUserInputTime": "2026-11-29T09:20:00Z",
                "lastModifiedTime": "2026-11-29T09:20:05Z",
                "annotations": {},
                "trajectoryMetadata": {"rootConversationId": side_late},
                "trajectoryType": "CORTEX_TRAJECTORY_TYPE_SIDE_QUESTION",
            }),
        );
        // Probe 1: parentReferences not populated yet -> no pin yet.
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(!f.pinned(f.cid));
        // Now parentReferences becomes available; hook arrives -> must resolve and pin!
        f.backend.parent_refs_by_cid.borrow_mut().insert(
            side_late.into(),
            vec![json!({"conversationId": f.cid, "referenceType": "CORTEX_TRAJECTORY_REFERENCE_TYPE_FORK"})],
        );
        sync_all_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            Some(side_late),
            Some("running"),
            true,
            None,
            false,
        );
        assert!(f.pinned(f.cid), "late-resolving /btw must not be permanently blacklisted");
        assert_eq!(f.title(f.cid), "🟢 测试任务");

        // [M7] While parent runs (or another /btw runs) and side_late is interrupted, running row must NOT leak side interruptedDetail!
        f.backend.traj_db.borrow_mut().get_mut(side_late).unwrap()["status"] =
            json!("CASCADE_RUN_STATUS_IDLE");
        let stop_q = StopInfo {
            termination_reason: "ERROR".into(),
            error: "HTTP 429 quota".into(),
        };
        sync_all_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            Some(side_late),
            Some("stopping"),
            false,
            Some(&stop_q),
            false,
        );
        f.set_run_state(f.cid, "RUN_STATE_RUNNING");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        let snap_m7 = get_snapshot_with(&f.backend, Some(&f.data_dir));
        let row_m7 = snap_m7["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == json!(f.cid))
            .unwrap();
        assert_eq!(row_m7["interrupted"], json!(false));
        assert_eq!(row_m7["interruptedDetail"], json!(""));
        assert_eq!(row_m7["interruptedReason"], json!(""));

        // [H4a] Idle auto-pinned chat unpinned manually -> starting a new run MUST auto-pin again (not just add 🟢).
        f.set_run_state(f.cid, "RUN_STATE_IDLE");
        clear_interrupted_with(&f.backend, &f.env, Some(&f.data_dir), Some(f.cid));
        assert!(f.pinned(f.cid));
        // Simulate user manually unpinning while idle, BEFORE next idle poll!
        f.backend.conv_db.borrow_mut().get_mut(f.cid).unwrap()["annotations"]["pinned"] =
            json!(false);
        // Immediately start a new run -> must re-pin!
        f.set_run_state(f.cid, "RUN_STATE_RUNNING");
        sync_all_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            Some(f.cid),
            Some("running"),
            true,
            None,
            false,
        );
        assert!(f.pinned(f.cid), "fresh run after idle unpin must auto-pin");
        assert_eq!(f.title(f.cid), "🟢 测试任务");

        // [H4b] Failed UpdateConversation rolls back managed_pins so next poll retries cleanly.
        f.set_run_state(f.cid, "RUN_STATE_IDLE");
        restore_all_managed_with(&f.backend, Some(&f.data_dir));
        assert!(!f.pinned(f.cid));
        *f.backend.fail_updates.borrow_mut() = true;
        f.set_run_state(f.cid, "RUN_STATE_RUNNING");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(!f.pinned(f.cid));
        let st_after_fail = load_state(&f.data_dir);
        assert!(!st_after_fail.managed_pins.iter().any(|p| p == f.cid));
        *f.backend.fail_updates.borrow_mut() = false;
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(f.pinned(f.cid), "retry after UpdateConversation failure must pin");

        // [C1] Clearing an error immediately reveals an existing persisted draft.
        f.set_run_state(f.cid, "RUN_STATE_IDLE");
        let drafts = json!({
            f.cid: {
                "editorStateJson": {"root": {"type": "root", "children": [{"type": "paragraph", "children": [{"type": "text", "text": "隐藏草稿"}]}]}},
                "media": []
            }
        });
        fs::write(
            &f.app_storage_path,
            json!({"conversation-input-drafts": drafts.to_string()}).to_string(),
        )
        .unwrap();
        sync_all_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            Some(f.cid),
            Some("stopping"),
            false,
            Some(&stop_q),
            false,
        );
        assert_eq!(f.title(f.cid), "🟡 测试任务");
        clear_interrupted_with(&f.backend, &f.env, Some(&f.data_dir), Some(f.cid));
        let st_after_clear = load_state(&f.data_dir);
        assert_eq!(
            st_after_clear
                .interrupted
                .get(f.cid)
                .and_then(|v| v.get("reason"))
                .and_then(|v| v.as_str()),
            Some("draft")
        );

        // [M6] RFC3339 timestamps with fractional seconds sort strictly after same second without fraction.
        let mut tmap = HashMap::new();
        tmap.insert(
            "a".into(),
            json!({"status": "CASCADE_RUN_STATUS_IDLE", "lastModifiedTime": "2026-11-29T09:00:00Z", "annotations": {}, "trajectoryMetadata": {}}),
        );
        tmap.insert(
            "b".into(),
            json!({"status": "CASCADE_RUN_STATUS_IDLE", "lastModifiedTime": "2026-11-29T09:00:00.500Z", "annotations": {}, "trajectoryMetadata": {}}),
        );
        let sorted = trajectories_to_conversations(Some(&tmap), 10, false);
        assert_eq!(sorted[0]["id"], json!("b"));
        assert_eq!(sorted[1]["id"], json!("a"));
    }

    #[test]
    fn test_theme_mode_config_persistence_and_fast_patch() {
        let f = Fixture::new("theme_mode_persist");
        assert_eq!(load_state(&f.data_dir).config.theme_mode, "auto");

        // Warm the snapshot cache first
        let snap0 = get_snapshot_with(&f.backend, Some(&f.data_dir));
        assert_eq!(snap0["config"]["theme_mode"], json!("auto"));
        let list_calls_before = *f.backend.list_calls.borrow();

        // Switch to dark mode (UI-only fast patch without full sync / extra RPC)
        let cfg_dark = update_config_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            ConfigPatch {
                theme_mode: Some("DARK".into()),
                ..Default::default()
            },
        );
        assert_eq!(cfg_dark.theme_mode, "dark");
        assert_eq!(load_state(&f.data_dir).config.theme_mode, "dark");
        assert_eq!(
            *f.backend.list_calls.borrow(),
            list_calls_before,
            "theme_mode-only patch must not trigger extra Language Server sync"
        );

        // Cached snapshot must reflect updated theme_mode immediately
        let cached = get_cached_snapshot(&f.data_dir, 30.0).expect("cached snapshot");
        assert_eq!(cached["config"]["theme_mode"], json!("dark"));

        // Invalid value must be ignored and preserve existing mode
        let cfg_invalid = update_config_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            ConfigPatch {
                theme_mode: Some("neon-purple".into()),
                ..Default::default()
            },
        );
        assert_eq!(cfg_invalid.theme_mode, "dark");

        // Switch to light, then back to auto
        let cfg_light = update_config_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            ConfigPatch {
                theme_mode: Some("light".into()),
                ..Default::default()
            },
        );
        assert_eq!(cfg_light.theme_mode, "light");

        let cfg_auto = update_config_with(
            &f.backend,
            &f.env,
            Some(&f.data_dir),
            ConfigPatch {
                theme_mode: Some("system".into()),
                ..Default::default()
            },
        );
        assert_eq!(cfg_auto.theme_mode, "auto");
    }

    #[test]
    fn test_side_question_repins_parent_after_native_unpin() {
        let f = Fixture::new("btw_repin_after_native_unpin");
        *f.backend.use_fast_trajectories.borrow_mut() = true;
        let side_cid = "dddd1111-2222-3333-4444-555555555555";
        let parent_cid = f.cid;

        // 1. Main conversation runs -> plugin pins it and adds 🟢
        f.set_run_state(parent_cid, "RUN_STATE_RUNNING");
        {
            let mut db = f.backend.conv_db.borrow_mut();
            let c = db.get_mut(parent_cid).unwrap();
            c["annotations"]["title"] = json!("主任务分析");
            c["annotations"]["pinned"] = json!(false);
            c["annotations"]["sideQuestionCascadeIds"] = json!([side_cid]);
        }
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(f.pinned(parent_cid));
        assert_eq!(f.title(parent_cid), "🟢 主任务分析");

        // 2. Main becomes idle & Antigravity desktop natively unpins it right as a /btw side chat starts running!
        f.set_run_state(parent_cid, "RUN_STATE_IDLE");
        f.backend.conv_db.borrow_mut().get_mut(parent_cid).unwrap()["annotations"]["pinned"] =
            json!(false);
        f.backend.traj_db.borrow_mut().insert(
            side_cid.into(),
            json!({
                "status": "CASCADE_RUN_STATUS_RUNNING",
                "summary": "顺便帮我查下日志",
                "lastUserInputTime": "2026-12-10T10:05:00Z",
                "lastModifiedTime": "2026-12-10T10:05:05Z",
                "annotations": {},
                "trajectoryMetadata": {"rootConversationId": side_cid},
                "trajectoryType": "CORTEX_TRAJECTORY_TYPE_SIDE_QUESTION",
            }),
        );
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(
            f.pinned(parent_cid),
            "Parent must be re-pinned when a new /btw side question turn starts running"
        );
        assert_eq!(f.title(parent_cid), "🟢 主任务分析");

        // 3. If user genuinely unpins manually mid-side-run without new input -> respect manual unpin
        f.backend.conv_db.borrow_mut().get_mut(parent_cid).unwrap()["annotations"]["pinned"] =
            json!(false);
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(
            !f.pinned(parent_cid),
            "Manual unpin during same side-question turn must be respected"
        );
        assert_eq!(f.title(parent_cid), "🟢 主任务分析");
    }

    #[test]
    fn test_missing_deleted_and_archived_conversation_cleanup() {
        let f = Fixture::new("missing_archived_cleanup");
        let cid = f.cid;

        // 1. Pin & badge a running conversation, plus record a dismissed interruption
        f.set_run_state(cid, "RUN_STATE_RUNNING");
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(f.pinned(cid));
        assert_eq!(f.title(cid), "🟢 测试任务");
        {
            let mut st = load_state(&f.data_dir);
            st.dismissed_interruptions.insert(cid.into(), "1:2026-12-29T00:00:00Z".into());
            save_state(&f.data_dir, &st);
        }

        // 2. Conversation file is deleted from disk / LS (404 on GetConversation) -> all tracking & dismissed cleared
        f.backend.conv_db.borrow_mut().remove(cid);
        let res_del = sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(res_del["ok"], json!(true));
        let st_del = load_state(&f.data_dir);
        assert!(!st_del.managed_pins.iter().any(|p| p == cid));
        assert!(!st_del.managed_titles.contains_key(cid));
        assert!(!st_del.active_runs.contains_key(cid));
        assert!(!st_del.dismissed_interruptions.contains_key(cid));
        assert_eq!(res_del["has_active"], json!(false));

        // 3. Re-add conversation, pin while running, then archive while idle -> unpins once & clears tracking
        f.backend.conv_db.borrow_mut().insert(
            cid.into(),
            json!({
                "id": cid,
                "metadata": {"createTime": "2026-12-29T09:00:00Z", "rootConversationId": cid},
                "annotations": {"title": "待归档任务", "pinned": false},
                "state": {"runState": "RUN_STATE_RUNNING", "summary": "待归档任务", "updateTime": "2026-12-29T09:00:00Z"},
            }),
        );
        sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert!(f.pinned(cid));

        {
            let mut db = f.backend.conv_db.borrow_mut();
            let c = db.get_mut(cid).unwrap();
            c["state"]["runState"] = json!("RUN_STATE_IDLE");
            c["annotations"]["archived"] = json!(true);
        }
        let res_arch = sync_all_with(&f.backend, &f.env, Some(&f.data_dir), None, None, false, None, false);
        assert_eq!(res_arch["ok"], json!(true));
        assert!(!f.pinned(cid), "archived idle conversation with managed pin must be unpinned");
        let st_arch = load_state(&f.data_dir);
        assert!(!st_arch.managed_pins.iter().any(|p| p == cid));
        assert!(!st_arch.managed_titles.contains_key(cid));
        assert_eq!(res_arch["has_active"], json!(false));

        // 4. Error helper classifies HTTP 404/400 and gRPC/Connect not_found / missing-file errors cleanly
        assert!(is_not_found_rpc_error(&RpcError::Http(404, "not found".into())));
        assert!(is_not_found_rpc_error(&RpcError::Http(400, "bad id".into())));
        assert!(is_not_found_rpc_error(&RpcError::Http(500, "code=not_found: no such file".into())));
        assert!(!is_not_found_rpc_error(&RpcError::Http(503, "temporarily unavailable".into())));
        assert!(!is_not_found_rpc_error(&RpcError::Transport("connection reset".into())));
    }
}
