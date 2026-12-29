use crate::config::{is_running_state, MonitorConfig};
use chrono::DateTime;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const INTERACTIVE_OR_TERMINAL_TOOLS: &[&str] = &[
    "finish",
    "ask_question",
    "ask_user_question",
    "notify_user",
    "exit_plan_mode",
    "swarm_wait",
];

#[derive(Debug, Clone, PartialEq)]
pub struct TailInterruption {
    pub kind: String,
    pub reason: String,
    pub detail: String,
    pub sig: String,
    pub ts: f64,
}

type TailCacheMap = HashMap<PathBuf, (SystemTime, u64, Vec<Value>)>;
type DraftCacheMap = HashMap<PathBuf, (SystemTime, u64, HashMap<String, String>)>;

fn tail_cache() -> &'static Mutex<TailCacheMap> {
    static CACHE: OnceLock<Mutex<TailCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn drafts_cache() -> &'static Mutex<DraftCacheMap> {
    static CACHE: OnceLock<Mutex<DraftCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn ctx_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:\[?[🟠🔴]\s*\d+(?:\.\d+)?[kM]\]?\s*)+").unwrap())
}

fn ctx_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:\s*\[?[🟠🔴]\s*\d+(?:\.\d+)?[kM]\]?)+$").unwrap())
}

fn non_interrupt_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)user_canceled|user canceled|cancelled by user|prohibited use|content safety|safety filter|malformed function call|function call is empty|model output must contain|invalid argument|permission denied|tool call denied",
        )
        .unwrap()
    })
}

fn quota_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)resource_exhausted|resource exhausted|\b429\b|too many requests|rate[\s_-]?limit|quota|usage limit|plan limit|limit exceeded|limit reached|exhausted|no capacity|capacity available|overloaded|service unavailable|\bunavailable\b|\b503\b|credit|billing|token budget|max_token_budget|额度|配额|限流|超限",
        )
        .unwrap()
    })
}

fn network_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)unexpected eof|\beof\b|timeout|timed out|deadline exceeded|context deadline|tls handshake|dial tcp|read tcp|write tcp|wsarecv|wsasend|forcibly closed|closed network connection|connection reset|reset by peer|connection refused|broken pipe|network|dns|no such host|unreachable|socket|proxy|stream reading error|stream was interrupted|stream interrupted|stream idle|request failed|api error|oauth2|failed to fetch|fetch failed|econnreset|etimedout|enotfound|ehostunreach|epipe|\bcode 500\b|\bcode 502\b|\bcode 504\b|\bhttp 500\b|\bhttp 502\b|\bhttp 504\b|bad gateway|gateway timeout|internal error|internal \(code 500\)|server error|disconnect|网络|超时|连接中断|断开",
        )
        .unwrap()
    })
}

pub fn strip_status_badges(title: &str, config: Option<&MonitorConfig>) -> String {
    if title.is_empty() {
        return String::new();
    }

    let mut leading: Vec<String> = ["🟢 ", "🟡 ", "🔵 ", "🟢", "🟡", "🔵"]
        .into_iter()
        .map(String::from)
        .collect();
    let mut trailing: Vec<String> = [" 🟡", "🟡", " 🟢", "🟢", " 🔵", "🔵"]
        .into_iter()
        .map(String::from)
        .collect();

    if let Some(cfg) = config {
        let rp = cfg.running_prefix.as_str();
        let rp_clean = rp.trim();
        for item in [rp, rp_clean] {
            if !item.is_empty() && !leading.iter().any(|x| x == item) {
                leading.insert(0, item.to_string());
            }
        }
        if !rp_clean.is_empty() {
            let sp = format!(" {rp_clean}");
            for item in [sp.as_str(), rp_clean] {
                if !trailing.iter().any(|x| x == item) {
                    trailing.insert(0, item.to_string());
                }
            }
        }
        for sym_raw in [cfg.interrupted_symbol.as_str(), cfg.task_symbol.as_str()] {
            let sym = sym_raw.trim();
            if !sym.is_empty() {
                let lead_sp = format!("{sym} ");
                for item in [lead_sp.as_str(), sym] {
                    if !leading.iter().any(|x| x == item) {
                        leading.insert(0, item.to_string());
                    }
                }
                let trail_sp = format!(" {sym}");
                for item in [trail_sp.as_str(), sym] {
                    if !trailing.iter().any(|x| x == item) {
                        trailing.insert(0, item.to_string());
                    }
                }
            }
        }
    }

    let mut result = title.to_string();
    loop {
        let mut changed = false;
        for pref in &leading {
            if !pref.is_empty() && result.starts_with(pref.as_str()) {
                result = result[pref.len()..].to_string();
                changed = true;
                break;
            }
        }
        let next_pre = ctx_prefix_re().replace(&result, "");
        if next_pre.as_ref() != result.as_str() {
            result = next_pre.into_owned();
            changed = true;
        }
        for suf in &trailing {
            if !suf.is_empty() && result.ends_with(suf.as_str()) {
                let new_len = result.len() - suf.len();
                result.truncate(new_len);
                changed = true;
                break;
            }
        }
        let next_suf = ctx_suffix_re().replace(&result, "");
        if next_suf.as_ref() != result.as_str() {
            result = next_suf.into_owned();
            changed = true;
        }
        if !changed {
            break;
        }
    }
    result.trim().to_string()
}

pub fn compose_title(
    clean_title: &str,
    run_state: &str,
    is_interrupted: bool,
    cfg: &MonitorConfig,
    has_bg_task: bool,
) -> String {
    let task_sym = if has_bg_task && cfg.task_badge {
        let t = cfg.task_symbol.trim();
        if t.is_empty() {
            "🔵"
        } else {
            t
        }
    } else {
        ""
    };

    if is_running_state(run_state) {
        if cfg.title_badge {
            if task_sym.is_empty() {
                return format!("{}{}", cfg.running_prefix, clean_title);
            }
            let r = cfg.running_prefix.trim();
            let run_sym = if r.is_empty() { "🟢" } else { r };
            return format!("{run_sym}{task_sym} {clean_title}");
        }
        return if task_sym.is_empty() {
            clean_title.to_string()
        } else {
            format!("{task_sym} {clean_title}")
        };
    }

    let mut left_parts: Vec<&str> = Vec::new();
    let mut right_part = "";
    if (run_state == "RUN_STATE_IDLE" || run_state.is_empty())
        && is_interrupted
        && cfg.interrupted_badge
    {
        let i = cfg.interrupted_symbol.trim();
        let sym = if i.is_empty() { "🟡" } else { i };
        if cfg.interrupted_badge_pos == "right" {
            right_part = sym;
        } else {
            left_parts.push(sym);
        }
    }
    if !task_sym.is_empty() {
        left_parts.push(task_sym);
    }

    let mut out = if left_parts.is_empty() {
        clean_title.to_string()
    } else {
        format!("{} {clean_title}", left_parts.join(""))
    };
    if !right_part.is_empty() {
        out = format!("{out} {right_part}");
    }
    out
}

pub fn truncate_summary(summary: &str, max_len: usize) -> String {
    let collapsed: Vec<&str> = summary.split_whitespace().collect();
    let text = collapsed.join(" ");
    let char_count = text.chars().count();
    if char_count <= max_len {
        return text;
    }
    let keep = max_len.saturating_sub(1);
    let prefix: String = text.chars().take(keep).collect();
    format!("{prefix}…")
}

pub fn parse_iso_ts(iso_str: &str) -> f64 {
    if iso_str.trim().is_empty() {
        return 0.0;
    }
    match DateTime::parse_from_rfc3339(iso_str.trim()) {
        Ok(dt) => {
            let secs = dt.timestamp() as f64;
            let nanos = f64::from(dt.timestamp_subsec_nanos()) / 1_000_000_000.0;
            secs + nanos
        }
        Err(_) => 0.0,
    }
}

pub fn classify_interruption(
    error_text: &str,
    termination_reason: &str,
) -> Option<(&'static str, String)> {
    let term = termination_reason.trim().to_ascii_uppercase();
    let err = error_text.split_whitespace().collect::<Vec<_>>().join(" ");

    if term == "USER_CANCELED" {
        return None;
    }
    if term == "MAX_TOKEN_BUDGET_EXCEEDED" {
        let msg = if err.is_empty() {
            "达到 Token 额度上限"
        } else {
            &err
        };
        return Some(("quota", truncate_summary(msg, 120)));
    }
    if !err.is_empty() && non_interrupt_re().is_match(&err) {
        return None;
    }
    if !err.is_empty() && quota_re().is_match(&err) {
        return Some(("quota", truncate_summary(&err, 120)));
    }
    if !err.is_empty() && network_re().is_match(&err) {
        return Some(("network", truncate_summary(&err, 120)));
    }
    if term == "ERROR" {
        let msg = if err.is_empty() { "任务因异常中断" } else { &err };
        return Some(("quota_or_network", truncate_summary(msg, 120)));
    }
    None
}

fn system_time_to_f64(t: SystemTime) -> f64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

fn read_transcript_tail_steps(
    cid: &str,
    app_data_roots: &[PathBuf],
    max_bytes: u64,
    max_steps: usize,
) -> (Vec<Value>, f64) {
    for root in app_data_roots {
        let path = root
            .join("brain")
            .join(cid)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let size = meta.len();
        let mtime_f64 = system_time_to_f64(mtime);

        if let Ok(guard) = tail_cache().lock() {
            if let Some((c_mtime, c_size, c_steps)) = guard.get(&path) {
                if *c_mtime == mtime && *c_size == size {
                    return (c_steps.clone(), mtime_f64);
                }
            }
        }

        let Ok(mut fp) = File::open(&path) else {
            return (Vec::new(), mtime_f64);
        };
        if size > max_bytes {
            let _ = fp.seek(SeekFrom::Start(size - max_bytes));
            let mut reader = BufReader::new(fp);
            let mut discard = Vec::new();
            let _ = reader.read_until(b'\n', &mut discard);
            let mut rest = Vec::new();
            let _ = reader.read_to_end(&mut rest);
            let chunk = String::from_utf8_lossy(&rest);
            return parse_and_cache_tail(path, mtime, size, mtime_f64, &chunk, max_steps);
        } else {
            let mut rest = Vec::new();
            let _ = fp.read_to_end(&mut rest);
            let chunk = String::from_utf8_lossy(&rest);
            return parse_and_cache_tail(path, mtime, size, mtime_f64, &chunk, max_steps);
        }
    }
    (Vec::new(), 0.0)
}

fn parse_and_cache_tail(
    path: PathBuf,
    mtime: SystemTime,
    size: u64,
    mtime_f64: f64,
    chunk: &str,
    max_steps: usize,
) -> (Vec<Value>, f64) {
    let mut steps = Vec::new();
    for raw_line in chunk.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) {
            steps.push(Value::Object(obj));
        }
    }
    if steps.len() > max_steps {
        let start = steps.len() - max_steps;
        steps = steps[start..].to_vec();
    }
    if let Ok(mut guard) = tail_cache().lock() {
        guard.insert(path, (mtime, size, steps.clone()));
    }
    (steps, mtime_f64)
}

fn extract_tool_names(step: &Value) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(arr) = step.get("tool_calls").and_then(|v| v.as_array()) {
        for tc in arr {
            if let Some(obj) = tc.as_object() {
                let direct = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let nested = obj
                    .get("tool")
                    .and_then(|t| t.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let name = if !direct.is_empty() { direct } else { nested };
                if !name.is_empty() {
                    names.push(name.to_string());
                }
            }
        }
    }
    names
}

pub fn inspect_tail_interruption(
    cid: &str,
    app_data_roots: &[PathBuf],
) -> Option<TailInterruption> {
    let (steps, mtime) = read_transcript_tail_steps(cid, app_data_roots, 24576, 8);
    if steps.is_empty() {
        return None;
    }
    let meaningful: Vec<&Value> = steps
        .iter()
        .filter(|s| {
            let t = s.get("type").and_then(|v| v.as_str()).unwrap_or("");
            t != "SYSTEM_MESSAGE" && t != "CHECKPOINT"
        })
        .collect();
    let last = *meaningful.last()?;
    let last_type = last.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let last_status = last.get("status").and_then(|v| v.as_str()).unwrap_or("");
    let step_idx = last.get("step_index").and_then(|v| v.as_i64()).unwrap_or(-1);
    let created_at = last.get("created_at").and_then(|v| v.as_str()).unwrap_or("");
    let sig_ts = if created_at.is_empty() {
        (mtime as i64).to_string()
    } else {
        created_at.to_string()
    };
    let sig = format!("{step_idx}:{sig_ts}");
    let parsed_ts = parse_iso_ts(created_at);
    let step_ts = if parsed_ts > 0.0 { parsed_ts } else { mtime };

    if last_type == "ERROR_MESSAGE" || (last_type == "PLANNER_RESPONSE" && last_status == "ERROR") {
        let extract_text = |v: Option<&Value>| -> String {
            match v {
                Some(Value::String(s)) => s.trim().to_string(),
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string(),
            }
        };
        let mut err_text = extract_text(last.get("error"));
        if err_text.is_empty() {
            err_text = extract_text(last.get("content"));
        }
        let (reason, detail) = classify_interruption(&err_text, "")?;
        return Some(TailInterruption {
            kind: "explicit".to_string(),
            reason: reason.to_string(),
            detail,
            sig,
            ts: step_ts,
        });
    }

    let mut incomplete = false;
    if last_type == "USER_INPUT" || last_status == "RUNNING" {
        incomplete = true;
    } else if last_type == "PLANNER_RESPONSE" {
        let tool_names = extract_tool_names(last);
        if !tool_names.is_empty()
            && !tool_names
                .iter()
                .any(|t| INTERACTIVE_OR_TERMINAL_TOOLS.contains(&t.as_str()))
        {
            incomplete = true;
        }
    } else if last_type == "GENERIC" && meaningful.len() > 1 {
        for prev in meaningful[..meaningful.len() - 1].iter().rev() {
            if prev.get("type").and_then(|v| v.as_str()) == Some("PLANNER_RESPONSE") {
                let tool_names = extract_tool_names(prev);
                if !tool_names.is_empty()
                    && !tool_names
                        .iter()
                        .any(|t| INTERACTIVE_OR_TERMINAL_TOOLS.contains(&t.as_str()))
                {
                    incomplete = true;
                }
                break;
            }
        }
    }

    if incomplete {
        return Some(TailInterruption {
            kind: "incomplete".to_string(),
            reason: "quota_or_network".to_string(),
            detail: "任务未正常结束（疑似额度耗尽或网络中断）".to_string(),
            sig,
            ts: step_ts,
        });
    }
    None
}

fn uuid_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
            .unwrap()
    })
}

fn extract_draft_target_cid(raw_key: &str) -> Option<String> {
    let key = raw_key.trim();
    if key.is_empty() || key == "__home__" {
        return None;
    }
    if key.starts_with("sideQuestionView") {
        // Side-question view keys may embed the parent/side UUID (e.g. sideQuestionView:<parent>:<side>);
        // bare "sideQuestionView" without a UUID cannot be attributed to a specific conversation.
        return uuid_re()
            .find_iter(key)
            .last()
            .map(|m| m.as_str().to_string());
    }
    Some(key.to_string())
}

fn extract_lexical_text(node: &Value, parts: &mut Vec<String>) -> bool {
    let Some(obj) = node.as_object() else {
        return false;
    };
    let node_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if node_type == "text" {
        if let Some(text) = obj.get("text").and_then(|v| v.as_str()) {
            if !text.trim().is_empty() {
                parts.push(text.to_string());
            }
        }
        return false;
    }
    let mut has_rich = !matches!(node_type, "root" | "paragraph" | "linebreak" | "");
    if let Some(children) = obj.get("children").and_then(|v| v.as_array()) {
        for child in children {
            if extract_lexical_text(child, parts) {
                has_rich = true;
            }
        }
    }
    has_rich
}

fn draft_preview(draft: &Value) -> Option<String> {
    let obj = draft.as_object()?;
    let has_media = obj
        .get("media")
        .and_then(|v| v.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    let mut parts = Vec::new();
    let mut has_rich = false;
    if let Some(root) = obj.get("editorStateJson").and_then(|e| e.get("root")) {
        if root.is_object() {
            has_rich = extract_lexical_text(root, &mut parts);
        }
    }
    let text_preview = truncate_summary(&parts.join(" "), 60);
    if !text_preview.is_empty() {
        return Some(format!("输入框草稿：{text_preview}"));
    }
    if has_media || has_rich {
        return Some("输入框中有未发送内容".to_string());
    }
    None
}

pub fn read_persisted_input_drafts(app_storage_paths: &[PathBuf]) -> HashMap<String, String> {
    let mut drafts_by_cid = HashMap::new();
    for path in app_storage_paths {
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let size = meta.len();

        if let Ok(guard) = drafts_cache().lock() {
            if let Some((c_mtime, c_size, c_map)) = guard.get(path) {
                if *c_mtime == mtime && *c_size == size {
                    for (k, v) in c_map {
                        drafts_by_cid.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                    continue;
                }
            }
        }

        let mut parsed_map = HashMap::new();
        if let Ok(raw_bytes) = fs::read(path) {
            let content = String::from_utf8_lossy(&raw_bytes);
            if let Ok(Value::Object(storage)) = serde_json::from_str::<Value>(&content) {
                let raw_drafts_val = match storage.get("conversation-input-drafts") {
                    Some(Value::String(s)) if !s.trim().is_empty() => {
                        serde_json::from_str::<Value>(s).ok()
                    }
                    Some(other) => Some(other.clone()),
                    None => None,
                };
                if let Some(Value::Object(drafts_obj)) = raw_drafts_val {
                    // Prefer direct conversation keys over sideQuestionView* keys when both map to the same CID.
                    let mut side_entries = Vec::new();
                    for (raw_cid, entry) in drafts_obj {
                        let Some(cid) = extract_draft_target_cid(&raw_cid) else {
                            continue;
                        };
                        if let Some(preview) = draft_preview(&entry) {
                            if raw_cid.trim().starts_with("sideQuestionView") {
                                side_entries.push((cid, preview));
                            } else {
                                parsed_map.insert(cid, preview);
                            }
                        }
                    }
                    for (cid, preview) in side_entries {
                        parsed_map.entry(cid).or_insert(preview);
                    }
                }
            }
        }

        if let Ok(mut guard) = drafts_cache().lock() {
            guard.insert(path.clone(), (mtime, size, parsed_map.clone()));
        }
        for (k, v) in parsed_map {
            drafts_by_cid.entry(k).or_insert(v);
        }
    }
    drafts_by_cid
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn test_quota_and_network_classification() {
        for msg in [
            "RESOURCE_EXHAUSTED: quota exceeded",
            "HTTP 429 Too Many Requests",
            "UNAVAILABLE (code 503): No capacity available for model gemini-4-neon-high",
            "达到额度限制",
        ] {
            let (r, d) = classify_interruption(msg, "").unwrap();
            assert_eq!(r, "quota", "{msg}");
            assert!(!d.is_empty());
        }
        assert_eq!(
            classify_interruption("", "MAX_TOKEN_BUDGET_EXCEEDED").unwrap().0,
            "quota"
        );

        for msg in [
            "stream reading error: unexpected EOF",
            "The stream was interrupted. Please continue the task you were working on.",
            "net/http: TLS handshake timeout",
            "wsarecv: An existing connection was forcibly closed",
            "INTERNAL (code 500): Internal error encountered.",
            "request failed (code 502): Bad Gateway",
            "stream idle timeout (5m0s): context deadline exceeded",
        ] {
            let (r, d) = classify_interruption(msg, "").unwrap();
            assert_eq!(r, "network", "{msg}");
            assert!(!d.is_empty());
        }

        for (msg, term) in [
            ("", "USER_CANCELED"),
            ("", "NO_TOOL_CALL"),
            ("Your previous response was blocked by content safety filters", "ERROR"),
            ("Malformed function call: Failed to parse function call", "ERROR"),
            ("tool call denied by pre-tool hook", "ERROR"),
        ] {
            assert!(classify_interruption(msg, term).is_none());
        }

        let (r, d) = classify_interruption("未知后端中断", "ERROR").unwrap();
        assert_eq!(r, "quota_or_network");
        assert_eq!(d, "未知后端中断");
    }

    #[test]
    fn test_strip_and_compose_badges() {
        let cfg_left = MonitorConfig {
            interrupted_badge_pos: "left".to_string(),
            ..Default::default()
        };
        let cfg_right = MonitorConfig {
            interrupted_badge_pos: "right".to_string(),
            ..Default::default()
        };

        assert_eq!(strip_status_badges("🟢 任务一", None), "任务一");
        assert_eq!(strip_status_badges("🔵 任务一", None), "任务一");
        assert_eq!(strip_status_badges("🟢🔵 任务一", None), "任务一");
        assert_eq!(strip_status_badges("🟡🔵 任务一", None), "任务一");
        assert_eq!(strip_status_badges("🔵 任务一 🟡", None), "任务一");
        assert_eq!(strip_status_badges("🟡 任务一", None), "任务一");
        assert_eq!(strip_status_badges("任务一 🟡", None), "任务一");
        assert_eq!(strip_status_badges("🟠400k 任务一 [🔴500k]", None), "任务一");

        assert_eq!(
            compose_title("任务一", "RUN_STATE_RUNNING", false, &cfg_left, false),
            "🟢 任务一"
        );
        assert_eq!(
            compose_title("任务一", "RUN_STATE_RUNNING", false, &cfg_left, true),
            "🟢🔵 任务一"
        );
        assert_eq!(
            compose_title("任务一", "RUN_STATE_CANCELLING", true, &cfg_left, false),
            "任务一"
        );
        assert_eq!(
            compose_title("任务一", "RUN_STATE_CANCELLING", false, &cfg_left, true),
            "🔵 任务一"
        );
        assert_eq!(
            compose_title("任务一", "RUN_STATE_IDLE", true, &cfg_left, false),
            "🟡 任务一"
        );
        assert_eq!(
            compose_title("任务一", "RUN_STATE_IDLE", true, &cfg_left, true),
            "🟡🔵 任务一"
        );
        assert_eq!(
            compose_title("任务一", "RUN_STATE_IDLE", true, &cfg_right, false),
            "任务一 🟡"
        );
        assert_eq!(
            compose_title("任务一", "RUN_STATE_IDLE", true, &cfg_right, true),
            "🔵 任务一 🟡"
        );
        assert_eq!(
            compose_title("任务一", "RUN_STATE_IDLE", false, &cfg_left, true),
            "🔵 任务一"
        );
        assert_eq!(
            compose_title("任务一", "RUN_STATE_IDLE", false, &cfg_left, false),
            "任务一"
        );
    }

    #[test]
    fn test_inspect_tail_and_drafts() {
        let tmp = env::temp_dir().join(format!("cm_cls_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let cid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let logs_dir = tmp.join("brain").join(cid).join(".system_generated").join("logs");
        fs::create_dir_all(&logs_dir).unwrap();
        let t_path = logs_dir.join("transcript.jsonl");

        let write_steps = |steps: Vec<Value>| {
            let mut s = String::new();
            for item in steps {
                s.push_str(&item.to_string());
                s.push('\n');
            }
            fs::write(&t_path, s).unwrap();
        };

        write_steps(vec![
            serde_json::json!({"step_index": 1, "type": "ERROR_MESSAGE", "status": "DONE", "error": "HTTP 429 rate limit", "created_at": "2026-11-29T09:00:00Z"}),
            serde_json::json!({"step_index": 2, "type": "SYSTEM_MESSAGE", "status": "DONE", "content": "ignored"}),
        ]);
        let res = inspect_tail_interruption(cid, &[tmp.clone()]).unwrap();
        assert_eq!(res.kind, "explicit");
        assert_eq!(res.reason, "quota");

        write_steps(vec![
            serde_json::json!({"step_index": 3, "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": [{"name": "run_command"}], "created_at": "2026-11-29T09:01:00Z"}),
            serde_json::json!({"step_index": 4, "type": "GENERIC", "status": "DONE", "created_at": "2026-11-29T09:01:05Z"}),
        ]);
        let res2 = inspect_tail_interruption(cid, &[tmp.clone()]).unwrap();
        assert_eq!(res2.kind, "incomplete");

        write_steps(vec![
            serde_json::json!({"step_index": 5, "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": [{"name": "ask_question"}], "created_at": "2026-11-29T09:02:00Z"}),
            serde_json::json!({"step_index": 6, "type": "GENERIC", "status": "DONE", "created_at": "2026-11-29T09:02:05Z"}),
        ]);
        assert!(inspect_tail_interruption(cid, &[tmp.clone()]).is_none());

        let storage_path = tmp.join("app_storage.json");
        let payload = serde_json::json!({
            "cid-text": {
                "editorStateJson": {"root": {"type": "root", "children": [{"type": "paragraph", "children": [{"type": "text", "text": "继续修复这个问题"}]}]}},
                "media": []
            },
            "cid-media": {
                "editorStateJson": {"root": {"type": "root", "children": [{"type": "paragraph", "children": []}]}},
                "media": [{"mediaId": "m1"}]
            },
            "cid-empty": {
                "editorStateJson": {"root": {"type": "root", "children": [{"type": "paragraph", "children": [{"type": "text", "text": "   "}]}]}},
                "media": []
            },
            "__home__": {
                "editorStateJson": {"root": {"type": "root", "children": [{"type": "paragraph", "children": [{"type": "text", "text": "ignored"}]}]}},
                "media": []
            },
            "sideQuestionView": {
                "editorStateJson": {"root": {"type": "root", "children": [{"type": "paragraph", "children": [{"type": "text", "text": "bare ignored"}]}]}},
                "media": []
            },
            "sideQuestionView:11111111-2222-3333-4444-555555555555:66666666-7777-8888-9999-000000000000": {
                "editorStateJson": {"root": {"type": "root", "children": [{"type": "paragraph", "children": [{"type": "text", "text": "btw侧边草稿"}]}]}},
                "media": []
            }
        });
        fs::write(
            &storage_path,
            serde_json::json!({"conversation-input-drafts": payload.to_string()}).to_string(),
        )
        .unwrap();
        let drafts = read_persisted_input_drafts(&[storage_path]);
        assert!(drafts.get("cid-text").unwrap().contains("继续修复这个问题"));
        assert_eq!(drafts.get("cid-media").unwrap(), "输入框中有未发送内容");
        assert!(!drafts.contains_key("cid-empty"));
        assert!(!drafts.contains_key("__home__"));
        assert!(!drafts.contains_key("sideQuestionView"));
        assert!(drafts
            .get("66666666-7777-8888-9999-000000000000")
            .unwrap()
            .contains("btw侧边草稿"));

        write_steps(vec![
            serde_json::json!({"step_index": 7, "type": "ERROR_MESSAGE", "status": "DONE", "error": "", "content": "HTTP 429 Too Many Requests", "created_at": "2026-11-29T09:03:00Z"}),
        ]);
        let res_empty_err = inspect_tail_interruption(cid, std::slice::from_ref(&tmp)).unwrap();
        assert_eq!(res_empty_err.reason, "quota");

        write_steps(vec![
            serde_json::json!({"step_index": 8, "type": "ERROR_MESSAGE", "status": "DONE", "error": {"code": 503, "message": "service unavailable"}, "created_at": "2026-11-29T09:04:00Z"}),
        ]);
        let res_obj_err = inspect_tail_interruption(cid, std::slice::from_ref(&tmp)).unwrap();
        assert_eq!(res_obj_err.reason, "quota");

        // Swarm wait and ask_user_question cleanly park the turn and must NOT be flagged incomplete
        write_steps(vec![
            serde_json::json!({"step_index": 9, "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": [{"name": "swarm_wait"}], "created_at": "2026-11-29T09:05:00Z"}),
        ]);
        assert!(inspect_tail_interruption(cid, std::slice::from_ref(&tmp)).is_none());

        write_steps(vec![
            serde_json::json!({"step_index": 10, "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": [{"name": "ask_user_question"}], "created_at": "2026-11-29T09:06:00Z"}),
        ]);
        assert!(inspect_tail_interruption(cid, std::slice::from_ref(&tmp)).is_none());

        let _ = fs::remove_dir_all(&tmp);
    }
}
