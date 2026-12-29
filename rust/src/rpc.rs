use crate::classifier::parse_iso_ts;
use crate::config::{
    atomic_write_file, default_app_data_roots, get_data_dir, home_dir, now_unix_f64, pid_alive,
    plugin_root,
};
use crate::translator;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Read;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone)]
pub enum RpcError {
    Http(u16, String),
    Transport(String),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::Http(code, msg) => write!(f, "HTTP {code}: {msg}"),
            RpcError::Transport(msg) => write!(f, "{msg}"),
        }
    }
}

#[derive(Default)]
struct LsCache {
    addr: Option<String>,
    csrf: Option<String>,
    ts: Option<Instant>,
}

fn ls_cache() -> &'static Mutex<LsCache> {
    static CACHE: OnceLock<Mutex<LsCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LsCache::default()))
}

pub trait LsBackend {
    fn find_language_server_info(
        &self,
        force_refresh: bool,
        data_dir: Option<&Path>,
    ) -> Option<(String, String)>;
    fn rpc_conversation(
        &self,
        method: &str,
        payload: &Value,
        addr: &str,
        csrf: &str,
    ) -> Result<Value, RpcError>;
    fn list_all_conversations(
        &self,
        addr: &str,
        csrf: &str,
        page_size: usize,
        max_pages: usize,
    ) -> Result<Vec<Value>, RpcError>;
    fn list_background_tasks(&self, addr: &str, csrf: &str) -> HashMap<String, Vec<Value>>;
    fn list_cascade_trajectories(
        &self,
        addr: &str,
        csrf: &str,
    ) -> Option<HashMap<String, Value>>;
    fn stream_agent_state_snapshot(&self, cid: &str, addr: &str, csrf: &str) -> Value;
    fn translate_titles(
        &self,
        titles: &[String],
        data_dir: &Path,
        allow_network: bool,
        max_batch: usize,
    ) -> HashMap<String, String>;
}

pub struct RealLsBackend;

impl LsBackend for RealLsBackend {
    fn find_language_server_info(
        &self,
        force_refresh: bool,
        data_dir: Option<&Path>,
    ) -> Option<(String, String)> {
        find_language_server_info(force_refresh, data_dir)
    }

    fn rpc_conversation(
        &self,
        method: &str,
        payload: &Value,
        addr: &str,
        csrf: &str,
    ) -> Result<Value, RpcError> {
        rpc_conversation(method, payload, Some(addr), Some(csrf))
    }

    fn list_all_conversations(
        &self,
        addr: &str,
        csrf: &str,
        page_size: usize,
        max_pages: usize,
    ) -> Result<Vec<Value>, RpcError> {
        list_all_conversations(addr, csrf, page_size, max_pages)
    }

    fn list_background_tasks(&self, addr: &str, csrf: &str) -> HashMap<String, Vec<Value>> {
        list_background_tasks(Some(addr), Some(csrf), 3.0)
    }

    fn list_cascade_trajectories(
        &self,
        addr: &str,
        csrf: &str,
    ) -> Option<HashMap<String, Value>> {
        list_cascade_trajectories(Some(addr), Some(csrf), 3.0)
    }

    fn stream_agent_state_snapshot(&self, cid: &str, addr: &str, csrf: &str) -> Value {
        stream_agent_state_snapshot(cid, Some(addr), Some(csrf), 2.0)
    }

    fn translate_titles(
        &self,
        titles: &[String],
        data_dir: &Path,
        allow_network: bool,
        max_batch: usize,
    ) -> HashMap<String, String> {
        translator::translate_clean_titles(titles, data_dir, allow_network, 5.0, max_batch)
    }
}

pub fn invalidate_ls_cache() {
    if let Ok(mut guard) = ls_cache().lock() {
        guard.addr = None;
        guard.csrf = None;
        guard.ts = None;
    }
}

fn has_env_ls() -> bool {
    !env::var("ANTIGRAVITY_LS_ADDRESS")
        .unwrap_or_default()
        .trim()
        .is_empty()
        && !env::var("ANTIGRAVITY_CSRF_TOKEN")
            .unwrap_or_default()
            .trim()
            .is_empty()
}

fn shared_rpc_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_millis(600))
            .timeout_read(Duration::from_secs(15))
            .timeout_write(Duration::from_secs(3))
            .build()
    })
}

fn post_connect_json(
    url: &str,
    csrf: &str,
    body: &str,
    timeout: Duration,
) -> Result<Value, RpcError> {
    let resp = shared_rpc_agent()
        .post(url)
        .timeout(timeout)
        .set("Content-Type", "application/json")
        .set("Connect-Protocol-Version", "1")
        .set("x-antigravity-csrf-token", csrf)
        .set("x-codeium-csrf-token", csrf)
        .send_string(body);

    match resp {
        Ok(r) => {
            let raw = r.into_string().unwrap_or_default();
            if raw.trim().is_empty() {
                Ok(json!({}))
            } else {
                serde_json::from_str(raw.trim()).map_err(|e| RpcError::Transport(e.to_string()))
            }
        }
        Err(ureq::Error::Status(code, r)) => {
            let raw = r.into_string().unwrap_or_default();
            Err(RpcError::Http(code, raw))
        }
        Err(ureq::Error::Transport(e)) => Err(RpcError::Transport(e.to_string())),
    }
}

fn probe_ls_endpoint(addr: &str, csrf: &str) -> bool {
    let Ok(health) = shared_rpc_agent()
        .get(&format!("http://{addr}/healthz"))
        .timeout(Duration::from_millis(600))
        .call()
    else {
        return false;
    };
    if health.status() != 200 {
        return false;
    }

    let url = format!("http://{addr}/product.v1.ConversationService/GetConversation");
    let body = r#"{"conversationId":"00000000-0000-0000-0000-000000000000"}"#;
    match post_connect_json(&url, csrf, body, Duration::from_millis(800)) {
        Ok(_) => true,
        Err(RpcError::Http(code, _)) => code != 401 && code != 403,
        Err(RpcError::Transport(_)) => false,
    }
}

fn save_endpoint_hint(data_dir: Option<&Path>, addr: &str, csrf: &str) {
    let resolved = get_data_dir(data_dir);
    let path = resolved.join("ls_endpoint.json");
    let payload = json!({ "addr": addr, "csrf": csrf, "ts": now_unix_f64() });
    if let Ok(s) = serde_json::to_string(&payload) {
        let _ = atomic_write_file(&path, s.as_bytes());
    }
}

pub fn find_language_server_info(
    force_refresh: bool,
    data_dir: Option<&Path>,
) -> Option<(String, String)> {
    let env_addr = env::var("ANTIGRAVITY_LS_ADDRESS").unwrap_or_default();
    let env_csrf = env::var("ANTIGRAVITY_CSRF_TOKEN").unwrap_or_default();
    if !env_addr.trim().is_empty() && !env_csrf.trim().is_empty() {
        let addr = env_addr.trim().replace("localhost:", "127.0.0.1:");
        let csrf = env_csrf.trim().to_string();
        save_endpoint_hint(data_dir, &addr, &csrf);
        return Some((addr, csrf));
    }

    let now = Instant::now();
    if !force_refresh {
        if let Ok(guard) = ls_cache().lock() {
            if let (Some(addr), Some(csrf), Some(ts)) = (&guard.addr, &guard.csrf, guard.ts) {
                if now.duration_since(ts).as_secs_f64() < 60.0 {
                    return Some((addr.clone(), csrf.clone()));
                }
            }
        }
    }

    let hint_path = get_data_dir(data_dir).join("ls_endpoint.json");
    if let Ok(raw) = fs::read_to_string(&hint_path) {
        if let Ok(hint) = serde_json::from_str::<Value>(&raw) {
            let h_addr = hint
                .get("addr")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .replace("localhost:", "127.0.0.1:");
            let h_csrf = hint
                .get("csrf")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if !h_addr.is_empty() && !h_csrf.is_empty() && probe_ls_endpoint(&h_addr, &h_csrf) {
                if let Ok(mut guard) = ls_cache().lock() {
                    guard.addr = Some(h_addr.clone());
                    guard.csrf = Some(h_csrf.clone());
                    guard.ts = Some(now);
                }
                return Some((h_addr, h_csrf));
            }
        }
    }

    let home = home_dir()?;
    let mut candidates: Vec<(SystemTime, PathBuf)> = Vec::new();
    for sub in ["antigravity", "antigravity-ide", "antigravity-cli"] {
        let ddir = home.join(".gemini").join(sub).join("daemon");
        if let Ok(entries) = fs::read_dir(&ddir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|s| s.to_str()) == Some("json") {
                    let mtime = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    candidates.push((mtime, p));
                }
            }
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));

    for (_, fpath) in candidates.into_iter().take(12) {
        let Ok(raw) = fs::read_to_string(&fpath) else {
            continue;
        };
        let Ok(info) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(pid) = info.get("pid").and_then(|v| v.as_i64()) {
            if !pid_alive(pid) {
                continue;
            }
        }
        let port = info.get("httpPort").and_then(|v| v.as_u64());
        let csrf = info.get("csrfToken").and_then(|v| v.as_str());
        if let (Some(port), Some(csrf)) = (port, csrf) {
            if csrf.is_empty() {
                continue;
            }
            let addr = format!("127.0.0.1:{port}");
            if probe_ls_endpoint(&addr, csrf) {
                if let Ok(mut guard) = ls_cache().lock() {
                    guard.addr = Some(addr.clone());
                    guard.csrf = Some(csrf.to_string());
                    guard.ts = Some(now);
                }
                save_endpoint_hint(data_dir, &addr, csrf);
                return Some((addr, csrf.to_string()));
            }
        }
    }
    None
}

pub fn rpc_conversation(
    method: &str,
    payload: &Value,
    addr: Option<&str>,
    csrf: Option<&str>,
) -> Result<Value, RpcError> {
    let (resolved_addr, resolved_csrf) = match (addr, csrf) {
        (Some(a), Some(c)) if !a.is_empty() && !c.is_empty() => (a.to_string(), c.to_string()),
        _ => find_language_server_info(false, None)
            .ok_or_else(|| RpcError::Transport("Antigravity Language Server 未连接".to_string()))?,
    };

    let url = format!("http://{resolved_addr}/product.v1.ConversationService/{method}");
    let body = serde_json::to_string(payload).map_err(|e| RpcError::Transport(e.to_string()))?;

    match post_connect_json(&url, &resolved_csrf, &body, Duration::from_secs(15)) {
        Ok(v) => Ok(v),
        Err(err @ (RpcError::Transport(_) | RpcError::Http(401 | 403, _))) => {
            if !has_env_ls() {
                invalidate_ls_cache();
                if let Some((addr2, csrf2)) = find_language_server_info(true, None) {
                    if addr2 != resolved_addr || csrf2 != resolved_csrf {
                        let url2 = format!("http://{addr2}/product.v1.ConversationService/{method}");
                        return post_connect_json(&url2, &csrf2, &body, Duration::from_secs(15));
                    }
                }
            }
            Err(err)
        }
        Err(other) => Err(other),
    }
}

pub fn list_all_conversations(
    addr: &str,
    csrf: &str,
    page_size: usize,
    max_pages: usize,
) -> Result<Vec<Value>, RpcError> {
    let mut items = Vec::new();
    let mut page_token = String::new();
    for _ in 0..max_pages {
        let mut req_body = Map::new();
        req_body.insert("pageSize".into(), json!(page_size));
        req_body.insert("includeArchived".into(), json!(false));
        req_body.insert("parentConversationId".into(), json!(""));
        if !page_token.is_empty() {
            req_body.insert("pageToken".into(), json!(page_token));
        }
        let resp = rpc_conversation(
            "ListConversations",
            &Value::Object(req_body),
            Some(addr),
            Some(csrf),
        )?;
        if let Some(arr) = resp.get("conversations").and_then(|v| v.as_array()) {
            items.extend(arr.iter().cloned());
        }
        page_token = resp
            .get("nextPageToken")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if page_token.is_empty() {
            break;
        }
    }
    Ok(items)
}

pub fn is_child_conversation(conv: &Value) -> bool {
    let Some(obj) = conv.as_object() else {
        return false;
    };
    let cid = obj.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let meta = obj.get("metadata").and_then(|v| v.as_object());
    if let Some(m) = meta {
        if m.get("parentConversationId")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false)
        {
            return true;
        }
        let root_id = m
            .get("rootConversationId")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !root_id.is_empty() && !cid.is_empty() && root_id != cid {
            return true;
        }
    }
    false
}

pub fn stream_agent_state_snapshot(
    cid: &str,
    addr: Option<&str>,
    csrf: Option<&str>,
    timeout_sec: f64,
) -> Value {
    if cid.is_empty() {
        return json!({});
    }
    let (resolved_addr, resolved_csrf) = match (addr, csrf) {
        (Some(a), Some(c)) if !a.is_empty() && !c.is_empty() => (a.to_string(), c.to_string()),
        _ => match find_language_server_info(false, None) {
            Some(pair) => pair,
            None => return json!({}),
        },
    };
    let payload = json!({
        "conversationId": cid,
        "initialStepsPageBounds": {"startIndex": 0, "endIndexExclusive": 0},
        "initialGeneratorMetadatasPageBounds": {"startIndex": 0, "endIndexExclusive": 0},
        "initialExecutorMetadatasPageBounds": {"startIndex": 0, "endIndexExclusive": 0},
        "disableRehydration": true
    });
    let Ok(raw_json) = serde_json::to_vec(&payload) else {
        return json!({});
    };
    let mut frame = Vec::with_capacity(5 + raw_json.len());
    frame.push(0u8);
    frame.extend_from_slice(&(raw_json.len() as u32).to_be_bytes());
    frame.extend_from_slice(&raw_json);

    fn post_stream_once(
        addr: &str,
        csrf: &str,
        frame: &[u8],
        timeout: Duration,
    ) -> Result<Value, Option<u16>> {
        let url = format!(
            "http://{addr}/exa.language_server_pb.LanguageServerService/StreamAgentStateUpdates"
        );
        let resp = match shared_rpc_agent()
            .post(&url)
            .timeout(timeout)
            .set("Content-Type", "application/connect+json")
            .set("Connect-Protocol-Version", "1")
            .set("x-antigravity-csrf-token", csrf)
            .set("x-codeium-csrf-token", csrf)
            .send_bytes(frame)
        {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) => return Err(Some(code)),
            Err(ureq::Error::Transport(_)) => return Err(None),
        };
        let mut reader = resp.into_reader();
        let mut hdr = [0u8; 5];
        if reader.read_exact(&mut hdr).is_err() {
            return Ok(json!({}));
        }
        let flags = hdr[0];
        let length = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        if flags != 0 || length == 0 || length > 8 * 1024 * 1024 {
            return Ok(json!({}));
        }
        let mut body = vec![0u8; length];
        if reader.read_exact(&mut body).is_err() {
            return Ok(json!({}));
        }
        let Ok(obj) = serde_json::from_slice::<Value>(&body) else {
            return Ok(json!({}));
        };
        match obj.get("update") {
            Some(Value::Object(m)) => Ok(Value::Object(m.clone())),
            _ => Ok(json!({})),
        }
    }

    let timeout = Duration::from_secs_f64(timeout_sec.max(0.2));
    match post_stream_once(&resolved_addr, &resolved_csrf, &frame, timeout) {
        Ok(v) => v,
        Err(status_opt)
            if (status_opt.is_none() || matches!(status_opt, Some(401 | 403))) && !has_env_ls() =>
        {
            invalidate_ls_cache();
            if let Some((addr2, csrf2)) = find_language_server_info(true, None) {
                if addr2 != resolved_addr || csrf2 != resolved_csrf {
                    return post_stream_once(&addr2, &csrf2, &frame, timeout)
                        .unwrap_or_else(|_| json!({}));
                }
            }
            json!({})
        }
        Err(_) => json!({}),
    }
}

pub fn extract_queued_user_messages(agent_state_update: &Value) -> Vec<Value> {
    let Some(obj) = agent_state_update.as_object() else {
        return Vec::new();
    };
    let Some(pam) = obj
        .get("pendingAgentMessagesUpdate")
        .and_then(|v| v.get("pendingAgentMessages"))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };

    let mut queued = Vec::new();
    for item in pam {
        let Some(m) = item.as_object() else {
            continue;
        };
        if m.get("hideFromUser").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let is_user = m.get("sender").and_then(|v| v.as_str()) == Some("user");
        let has_step_payload = m
            .get("stepPayload")
            .map(|v| match v {
                Value::Null => false,
                Value::String(s) => !s.is_empty(),
                Value::Object(o) => !o.is_empty(),
                Value::Array(a) => !a.is_empty(),
                Value::Bool(b) => *b,
                Value::Number(_) => true,
            })
            .unwrap_or(false);
        if is_user || has_step_payload {
            queued.push(item.clone());
        }
    }
    queued
}

fn rpc_ls_service(
    method: &str,
    payload: Option<&Value>,
    addr: Option<&str>,
    csrf: Option<&str>,
    timeout_sec: f64,
) -> Option<Value> {
    let (resolved_addr, resolved_csrf) = match (addr, csrf) {
        (Some(a), Some(c)) if !a.is_empty() && !c.is_empty() => (a.to_string(), c.to_string()),
        _ => find_language_server_info(false, None)?,
    };
    let url = format!("http://{resolved_addr}/exa.language_server_pb.LanguageServerService/{method}");
    let body = serde_json::to_string(payload.unwrap_or(&json!({}))).ok()?;
    let timeout = Duration::from_secs_f64(timeout_sec.max(0.2));
    match post_connect_json(&url, &resolved_csrf, &body, timeout) {
        Ok(Value::Object(m)) => Some(Value::Object(m)),
        Err(RpcError::Transport(_) | RpcError::Http(401 | 403, _)) if !has_env_ls() => {
            invalidate_ls_cache();
            if let Some((addr2, csrf2)) = find_language_server_info(true, None) {
                if addr2 != resolved_addr || csrf2 != resolved_csrf {
                    let url2 = format!(
                        "http://{addr2}/exa.language_server_pb.LanguageServerService/{method}"
                    );
                    if let Ok(Value::Object(m)) = post_connect_json(&url2, &csrf2, &body, timeout) {
                        return Some(Value::Object(m));
                    }
                }
            }
            None
        }
        _ => None,
    }
}

pub fn list_background_tasks(
    addr: Option<&str>,
    csrf: Option<&str>,
    timeout_sec: f64,
) -> HashMap<String, Vec<Value>> {
    let Some(data) = rpc_ls_service("ListBackgroundTasks", None, addr, csrf, timeout_sec) else {
        return HashMap::new();
    };
    let mut grouped: HashMap<String, Vec<Value>> = HashMap::new();
    if let Some(tasks) = data.get("tasks").and_then(|v| v.as_array()) {
        for entry in tasks {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let cid = obj
                .get("conversationId")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let Some(task) = obj.get("task").and_then(|v| v.as_object()) else {
                continue;
            };
            if cid.is_empty() {
                continue;
            }
            let tool_name = task.get("toolName").and_then(|v| v.as_str()).unwrap_or("");
            let summary = task
                .get("toolSummary")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| (!tool_name.is_empty()).then_some(tool_name))
                .unwrap_or("后台任务");
            grouped.entry(cid.to_string()).or_default().push(json!({
                "taskId": task.get("taskId").and_then(|v| v.as_str()).unwrap_or(""),
                "toolName": tool_name,
                "summary": summary,
                "isDaemon": task.get("isDaemon").and_then(|v| v.as_bool()).unwrap_or(false),
                "startTime": task.get("startTime").and_then(|v| v.as_str()).unwrap_or(""),
            }));
        }
    }
    grouped
}

pub fn list_cascade_trajectories(
    addr: Option<&str>,
    csrf: Option<&str>,
    timeout_sec: f64,
) -> Option<HashMap<String, Value>> {
    let data = rpc_ls_service("GetAllCascadeTrajectories", None, addr, csrf, timeout_sec)?;
    let mut out = HashMap::new();
    if let Some(summaries) = data.get("trajectorySummaries").and_then(|v| v.as_object()) {
        for (cid, summary) in summaries {
            if !cid.is_empty() && summary.is_object() {
                out.insert(cid.clone(), summary.clone());
            }
        }
    }
    Some(out)
}

pub fn extract_side_question_ids(traj: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    if let Some(ann) = traj.get("annotations").and_then(|v| v.as_object()) {
        if let Some(arr) = ann.get("sideQuestionCascadeIds").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if seen.insert(s.to_string()) {
                        ids.push(s.to_string());
                    }
                }
            }
        } else if let Some(s) = ann
            .get("sideQuestionCascadeIds")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if seen.insert(s.to_string()) {
                ids.push(s.to_string());
            }
        }
        if let Some(titles) = ann.get("sideQuestionTitles").and_then(|v| v.as_object()) {
            for k in titles.keys() {
                let s = k.trim();
                if !s.is_empty() && seen.insert(s.to_string()) {
                    ids.push(s.to_string());
                }
            }
        }
    }
    ids
}

pub fn extract_side_question_titles(traj: &Value) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(titles) = traj
        .get("annotations")
        .and_then(|a| a.get("sideQuestionTitles"))
        .and_then(|v| v.as_object())
    {
        for (k, v) in titles {
            let sid = k.trim();
            if sid.is_empty() {
                continue;
            }
            if let Some(t) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.insert(sid.to_string(), t.to_string());
            }
        }
    }
    out
}

pub fn extract_parent_reference_cid(agent_state_update: &Value) -> Option<String> {
    let refs = agent_state_update
        .get("mainTrajectoryUpdate")
        .and_then(|m| m.get("parentReferences"))
        .and_then(|v| v.as_array())?;
    let mut fallback: Option<String> = None;
    for item in refs {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let cid = obj
            .get("conversationId")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if cid.is_empty() {
            continue;
        }
        let ref_type = obj
            .get("referenceType")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if ref_type == "CORTEX_TRAJECTORY_REFERENCE_TYPE_FORK" {
            return Some(cid.to_string());
        }
        if fallback.is_none() {
            fallback = Some(cid.to_string());
        }
    }
    fallback
}

pub fn trajectory_run_state(traj: &Value) -> &'static str {
    match traj.get("status").and_then(|v| v.as_str()).unwrap_or("") {
        "CASCADE_RUN_STATUS_RUNNING" => "RUN_STATE_RUNNING",
        "CASCADE_RUN_STATUS_CANCELLING" => "RUN_STATE_CANCELLING",
        _ => "RUN_STATE_IDLE",
    }
}

pub fn trajectory_update_time(traj: &Value) -> &str {
    traj.get("lastModifiedTime")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| traj.get("createdTime").and_then(|v| v.as_str()))
        .unwrap_or("")
}

pub fn is_side_question_trajectory(traj: &Value) -> bool {
    traj.get("trajectoryType").and_then(|v| v.as_str())
        == Some("CORTEX_TRAJECTORY_TYPE_SIDE_QUESTION")
}

pub fn trajectories_have_run_status(trajectories: Option<&HashMap<String, Value>>) -> bool {
    let Some(map) = trajectories else {
        return false;
    };
    if map.is_empty() {
        return false;
    }
    map.values().any(|t| {
        t.get("status")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    })
}

pub fn trajectory_to_conversation(cid: &str, traj: &Value) -> Value {
    let ann = traj
        .get("annotations")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let mut meta = traj
        .get("trajectoryMetadata")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    if !meta.contains_key("createTime") {
        if let Some(ct) = traj.get("createdTime").filter(|v| !v.is_null()) {
            meta.insert("createTime".into(), ct.clone());
        }
    }
    let run_state = trajectory_run_state(traj);
    let update_time = trajectory_update_time(traj);
    json!({
        "id": cid,
        "metadata": meta,
        "annotations": ann,
        "state": {
            "runState": run_state,
            "summary": traj.get("summary").and_then(|v| v.as_str()).unwrap_or(""),
            "updateTime": update_time,
            "stepCount": traj.get("stepCount").cloned().unwrap_or_else(|| json!(0)),
        }
    })
}

pub fn trajectories_to_conversations(
    trajectories: Option<&HashMap<String, Value>>,
    limit: usize,
    include_archived: bool,
) -> Vec<Value> {
    if !trajectories_have_run_status(trajectories) {
        return Vec::new();
    }
    let Some(map) = trajectories else {
        return Vec::new();
    };
    let mut items: Vec<(f64, String, Value)> = Vec::new();
    for (cid, traj) in map {
        if cid.is_empty() || !traj.is_object() || is_side_question_trajectory(traj) {
            continue;
        }
        let archived = traj
            .get("annotations")
            .and_then(|a| a.get("archived"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !include_archived && archived {
            continue;
        }
        let conv = trajectory_to_conversation(cid, traj);
        if is_child_conversation(&conv) {
            continue;
        }
        let sort_key = traj
            .get("lastModifiedTime")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| traj.get("createdTime").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        let sort_ts = parse_iso_ts(&sort_key);
        items.push((sort_ts, sort_key, conv));
    }
    items.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.cmp(&a.1))
    });
    items.into_iter().take(limit).map(|(_, _, c)| c).collect()
}

fn norm_key(p: &Path) -> String {
    let abs = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = abs.to_string_lossy().to_string();
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s
    }
}

fn notify_endpoint_paths(data_dir: Option<&Path>) -> Vec<PathBuf> {
    let resolved = get_data_dir(data_dir);
    let mut candidates = vec![resolved.join("notify_endpoint.json")];
    let default_root_data = plugin_root().join("data");
    let default_plugin_dirs: Vec<PathBuf> = default_app_data_roots()
        .into_iter()
        .map(|r| r.join("plugin_data").join("conversation-monitor"))
        .collect();

    let rk = norm_key(&resolved);
    let matches_default = rk == norm_key(&default_root_data)
        || default_plugin_dirs.iter().any(|dp| rk == norm_key(dp));
    if matches_default {
        candidates.push(default_root_data.join("notify_endpoint.json"));
        for dp in default_plugin_dirs {
            candidates.push(dp.join("notify_endpoint.json"));
        }
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for p in candidates {
        let k = if cfg!(windows) {
            p.to_string_lossy().to_ascii_lowercase()
        } else {
            p.to_string_lossy().to_string()
        };
        if seen.insert(k) {
            out.push(p);
        }
    }
    out
}

pub fn save_notify_port(data_dir: &Path, port: u16) {
    let payload = json!({
        "port": port,
        "pid": std::process::id(),
        "ts": now_unix_f64(),
    });
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    for path in notify_endpoint_paths(Some(data_dir)) {
        let _ = atomic_write_file(&path, &bytes);
    }
}

pub fn send_hook_wakeup(data_dir: &Path, event_payload: &Value, timeout_sec: f64) -> bool {
    let mut raw = serde_json::to_vec(event_payload).unwrap_or_else(|_| b"{}".to_vec());
    if raw.len() > 8192 {
        let err_s = event_payload
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let truncated_err: String = err_s.chars().take(512).collect();
        let slim = json!({
            "event": event_payload.get("event").and_then(|v| v.as_str()).unwrap_or(""),
            "cid": event_payload.get("cid").and_then(|v| v.as_str()).unwrap_or(""),
            "termination_reason": event_payload.get("termination_reason").and_then(|v| v.as_str()).unwrap_or(""),
            "error": truncated_err,
        });
        raw = serde_json::to_vec(&slim).unwrap_or_else(|_| b"{}".to_vec());
    }

    let mut tried_ports = HashSet::new();
    let timeout = Duration::from_secs_f64(timeout_sec.max(0.05));
    for path in notify_endpoint_paths(Some(data_dir)) {
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(info) = serde_json::from_str::<Value>(&content) else {
            continue;
        };
        if let Some(pid) = info.get("pid").and_then(|v| v.as_i64()) {
            if pid > 0 && !pid_alive(pid) {
                continue;
            }
        }
        let port_u64 = info.get("port").and_then(|v| v.as_u64()).unwrap_or(0);
        if port_u64 == 0 || port_u64 > 65535 {
            continue;
        }
        let port = port_u64 as u16;
        if !tried_ports.insert(port) {
            continue;
        }
        if let Ok(sock) = UdpSocket::bind("127.0.0.1:0") {
            let _ = sock.set_read_timeout(Some(timeout));
            let _ = sock.set_write_timeout(Some(timeout));
            if sock.send_to(&raw, ("127.0.0.1", port)).is_ok() {
                let mut ack = [0u8; 64];
                if let Ok((n, _)) = sock.recv_from(&mut ack) {
                    if &ack[..n] == b"ok" {
                        return true;
                    }
                }
            }
        }
    }
    false
}
