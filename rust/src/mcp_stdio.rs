use crate::config::{
    get_data_dir, load_state, log_msg, plugin_root, MonitorConfig, DEFAULT_ACTIVE_POLL_SEC,
    DEFAULT_IDLE_POLL_SEC, SETTLE_POLL_SEC, UI_ACTIVE_WINDOW_SEC,
};
use crate::engine::{
    clear_interrupted, get_cached_snapshot, get_snapshot, process_hook_event, restore_all_managed,
    set_manual_pin, sync_all, translate_all_titles, update_config, ConfigPatch,
};
use crate::rpc::save_notify_port;
use crate::updater::{apply_plugin_update, boot_version, check_plugin_update, read_local_manifest};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::{self, BufRead, Write};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const APP_URI: &str = "ui://conversation-monitor/app.html";
const PROTOCOL_VERSION: &str = "2025-11-25";

#[derive(Default)]
struct SnapshotCacheInner {
    data: Option<Value>,
    ts: Option<Instant>,
}

struct SharedState {
    data_dir: PathBuf,
    server_version: String,
    snapshot_cache: Mutex<SnapshotCacheInner>,
    wake_pair: (Mutex<bool>, Condvar),
    hook_events: Mutex<VecDeque<Value>>,
    last_ui_touch: Mutex<Option<Instant>>,
    stop: AtomicBool,
    udp_port: AtomicU16,
}

impl SharedState {
    fn new(data_dir: PathBuf, server_version: String) -> Arc<Self> {
        Arc::new(Self {
            data_dir,
            server_version,
            snapshot_cache: Mutex::new(SnapshotCacheInner::default()),
            wake_pair: (Mutex::new(false), Condvar::new()),
            hook_events: Mutex::new(VecDeque::with_capacity(128)),
            last_ui_touch: Mutex::new(None),
            stop: AtomicBool::new(false),
            udp_port: AtomicU16::new(0),
        })
    }

    fn wake_udp(&self) {
        let port = self.udp_port.load(Ordering::Relaxed);
        if port > 0 {
            if let Ok(s) = UdpSocket::bind("127.0.0.1:0") {
                let _ = s.send_to(b"", ("127.0.0.1", port));
            }
        }
    }

    fn wake(&self) {
        let (lock, cvar) = &self.wake_pair;
        if let Ok(mut woken) = lock.lock() {
            *woken = true;
            cvar.notify_all();
        }
    }

    fn wait_wake(&self, timeout: Duration) {
        let (lock, cvar) = &self.wake_pair;
        let guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut guard = match cvar.wait_timeout_while(guard, timeout, |w| !*w) {
            Ok((g, _)) => g,
            Err(poisoned) => poisoned.into_inner().0,
        };
        *guard = false;
    }

    fn clear_snapshot_cache(&self) {
        if let Ok(mut g) = self.snapshot_cache.lock() {
            g.data = None;
            g.ts = None;
        }
    }

    fn mark_ui_active(&self) {
        if let Ok(mut g) = self.last_ui_touch.lock() {
            *g = Some(Instant::now());
        }
    }

    fn is_ui_active(&self) -> bool {
        self.last_ui_touch
            .lock()
            .ok()
            .and_then(|g| *g)
            .map(|t| t.elapsed().as_secs_f64() < UI_ACTIVE_WINDOW_SEC)
            .unwrap_or(false)
    }

    fn adopt_snapshot(&self, mut snap: Value) -> Value {
        if !self.server_version.is_empty() {
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("server_version".into(), json!(self.server_version));
            }
        }
        if let Ok(mut g) = self.snapshot_cache.lock() {
            g.data = Some(snap.clone());
            g.ts = Some(Instant::now());
        }
        snap
    }

    fn patch_cached_config(&self, cfg: &MonitorConfig) -> Value {
        if let Ok(mut g) = self.snapshot_cache.lock() {
            if let Some(Value::Object(ref mut obj)) = g.data {
                if let Ok(cfg_val) = serde_json::to_value(cfg) {
                    obj.insert("config".into(), cfg_val);
                }
                return Value::Object(obj.clone());
            }
        }
        self.refresh_snapshot(false, false)
    }

    fn refresh_snapshot(&self, force_sync: bool, force_full: bool) -> Value {
        if force_sync {
            let res = sync_all(Some(&self.data_dir), None, None, false, None, force_full);
            if res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                if let Some(cached) = get_cached_snapshot(&self.data_dir, 30.0) {
                    return self.adopt_snapshot(cached);
                }
            } else {
                self.clear_snapshot_cache();
            }
        }
        let snap = get_snapshot(Some(&self.data_dir));
        self.adopt_snapshot(snap)
    }

    fn get_cached_or_fresh(&self, max_age_sec: f64) -> Value {
        if let Ok(g) = self.snapshot_cache.lock() {
            if let (Some(data), Some(ts)) = (&g.data, g.ts) {
                let age = ts.elapsed().as_secs_f64();
                if age <= max_age_sec {
                    if age > 8.0 {
                        self.wake();
                    }
                    return data.clone();
                }
            }
        }
        if let Some(eng_cached) = get_cached_snapshot(&self.data_dir, max_age_sec) {
            return self.adopt_snapshot(eng_cached);
        }
        self.refresh_snapshot(false, false)
    }
}

fn format_summary_text(snap: &Value) -> String {
    if !snap.get("connected").and_then(|v| v.as_bool()).unwrap_or(false) {
        let err = snap.get("error").and_then(|v| v.as_str()).unwrap_or("未知错误");
        return format!("当前未连接到 Antigravity Language Server：{err}");
    }
    let counts = snap.get("counts");
    let running_c = counts.and_then(|c| c.get("running")).and_then(|v| v.as_u64()).unwrap_or(0);
    let intr_c = counts.and_then(|c| c.get("interrupted")).and_then(|v| v.as_u64()).unwrap_or(0);
    let tasks_c = counts.and_then(|c| c.get("tasks")).and_then(|v| v.as_u64()).unwrap_or(0);
    let pinned_c = counts.and_then(|c| c.get("pinned")).and_then(|v| v.as_u64()).unwrap_or(0);
    let side_running_c = counts.and_then(|c| c.get("sideRunning")).and_then(|v| v.as_u64()).unwrap_or(0);
    let side_intr_c = counts.and_then(|c| c.get("sideInterrupted")).and_then(|v| v.as_u64()).unwrap_or(0);
    let side_tasks_c = counts.and_then(|c| c.get("sideTasks")).and_then(|v| v.as_u64()).unwrap_or(0);
    let empty_vec = Vec::new();
    let convs = snap
        .get("conversations")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty_vec);

    let mut side_parts = Vec::new();
    if side_running_c > 0 {
        side_parts.push(format!("运行中 {side_running_c}"));
    }
    if side_intr_c > 0 {
        side_parts.push(format!("中断/待发 {side_intr_c}"));
    }
    if side_tasks_c > 0 {
        side_parts.push(format!("后台 {side_tasks_c}"));
    }
    let side_suffix = if side_parts.is_empty() {
        String::new()
    } else {
        format!("（含 /btw 侧边对话：{}）", side_parts.join("、"))
    };

    let mut lines = vec![format!(
        "对话状态监控：运行中 {running_c} 个，中断/待发 {intr_c} 个，后台任务 {tasks_c} 个，已置顶 {pinned_c} 个，共 {} 个对话。{side_suffix}",
        convs.len()
    )];

    let label = |c: &Value, pred: fn(&Value) -> bool| -> String {
        let base = c
            .get("title")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                c.get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .chars()
                    .take(8)
                    .collect()
            });
        let side_names: Vec<String> = c
            .get("sideQuestions")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|sq| pred(sq))
                    .take(3)
                    .map(|sq| {
                        sq.get("title")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .unwrap_or_else(|| {
                                sq.get("id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .chars()
                                    .take(8)
                                    .collect()
                            })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if side_names.is_empty() {
            base
        } else {
            format!("{base}（含 /btw：{}）", side_names.join("、"))
        }
    };

    let running_titles: Vec<String> = convs
        .iter()
        .filter(|c| c.get("runState").and_then(|v| v.as_str()) == Some("RUN_STATE_RUNNING"))
        .take(8)
        .map(|c| {
            label(c, |sq| {
                matches!(
                    sq.get("runState").and_then(|v| v.as_str()),
                    Some("RUN_STATE_RUNNING") | Some("RUN_STATE_CANCELLING")
                )
            })
        })
        .collect();
    if !running_titles.is_empty() {
        lines.push(format!("正在运行的对话：{}", running_titles.join("、")));
    }

    let intr_titles: Vec<String> = convs
        .iter()
        .filter(|c| c.get("interrupted").and_then(|v| v.as_bool()).unwrap_or(false))
        .take(8)
        .map(|c| label(c, |sq| sq.get("interrupted").and_then(|v| v.as_bool()).unwrap_or(false)))
        .collect();
    if !intr_titles.is_empty() {
        lines.push(format!("异常中断/待发的对话：{}", intr_titles.join("、")));
    }

    let task_titles: Vec<String> = convs
        .iter()
        .filter(|c| {
            c.get("hasBackgroundTask")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        })
        .take(8)
        .map(|c| {
            label(c, |sq| {
                sq.get("hasBackgroundTask")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
            })
        })
        .collect();
    if !task_titles.is_empty() {
        lines.push(format!("存在后台任务的对话：{}", task_titles.join("、")));
    }

    lines.join("\n")
}

fn tool_result(snap: Value) -> Value {
    json!({
        "content": [{"type": "text", "text": format_summary_text(&snap)}],
        "structuredContent": snap,
    })
}

fn tools_list_payload() -> Value {
    let pane_meta = json!({
        "ui": {"resourceUri": APP_URI},
        "com.google.antigravity/ui": {
            "entrypoints": [
                {"type": "aux_pane", "title": "对话状态监控"},
                {"type": "global", "title": "对话状态监控"}
            ]
        }
    });
    let app_only_meta = json!({"ui": {"visibility": ["app"]}});

    json!({
        "tools": [
            {
                "name": "open_conversation_monitor",
                "title": "打开对话状态监控面板",
                "description": "打开实时对话状态监控看板，显示主对话与 /btw 侧边对话的运行中 🟢、中断/队列待发/草稿 🟡、后台任务 🔵、自动置顶与英文标题自动汉化状态。",
                "inputSchema": {"properties": {}, "title": "open_conversation_monitorArguments", "type": "object"},
                "_meta": pane_meta,
            },
            {
                "name": "get_monitor_snapshot",
                "title": "获取对话状态监控快照",
                "description": "供界面轮询刷新所有对话的实时运行、中断、队列待发、后台任务与置顶状态。",
                "inputSchema": {"properties": {}, "title": "get_monitor_snapshotArguments", "type": "object"},
                "_meta": app_only_meta,
            },
            {
                "name": "sync_now",
                "title": "立即同步对话置顶与状态标识",
                "description": "立即扫描全部主对话及 /btw 侧边对话，并同步运行中置顶、🟢 运行标、🟡 中断/待发标、🔵 后台任务标与英文标题自动汉化。",
                "inputSchema": {"properties": {}, "title": "sync_nowArguments", "type": "object"},
            },
            {
                "name": "set_monitor_config",
                "title": "配置运行置顶、状态圆点、自动汉化与主题模式",
                "description": "开关自动置顶、点击切换后取消置顶(unpin_after_view)、运行中 🟢 标题标、后台任务 🔵 标题标、中断/队列待发/草稿 🟡 标题标、🟡 显示位置（left/right）、英文标题自动汉化(auto_translate)与面板外观主题(theme_mode: auto/dark/light)。",
                "inputSchema": {
                    "properties": {
                        "auto_pin": {"anyOf": [{"type": "boolean"}, {"type": "null"}], "default": null, "title": "Auto Pin"},
                        "unpin_after_view": {"anyOf": [{"type": "boolean"}, {"type": "null"}], "default": null, "title": "Unpin After View"},
                        "title_badge": {"anyOf": [{"type": "boolean"}, {"type": "null"}], "default": null, "title": "Title Badge"},
                        "interrupted_badge": {"anyOf": [{"type": "boolean"}, {"type": "null"}], "default": null, "title": "Interrupted Badge"},
                        "interrupted_badge_pos": {"anyOf": [{"type": "string"}, {"type": "null"}], "default": null, "title": "Interrupted Badge Pos"},
                        "task_badge": {"anyOf": [{"type": "boolean"}, {"type": "null"}], "default": null, "title": "Task Badge"},
                        "auto_translate": {"anyOf": [{"type": "boolean"}, {"type": "null"}], "default": null, "title": "Auto Translate"},
                        "theme_mode": {"anyOf": [{"type": "string", "enum": ["auto", "dark", "light"]}, {"type": "null"}], "default": null, "title": "Theme Mode"}
                    },
                    "title": "set_monitor_configArguments",
                    "type": "object"
                },
            },
            {
                "name": "translate_titles",
                "title": "立即汉化英文对话标题",
                "description": "扫描全部对话，将英文标题自动翻译为自然简体中文（自动保留 🟢/🔵/🟡 状态标）。",
                "inputSchema": {"properties": {}, "title": "translate_titlesArguments", "type": "object"},
            },
            {
                "name": "clear_interrupted",
                "title": "清除中断 🟡 标记",
                "description": "清除指定对话（或全部对话）因额度/网络中断产生的 🟡 黄色圆点标记。",
                "inputSchema": {
                    "properties": {
                        "conversation_id": {"anyOf": [{"type": "string"}, {"type": "null"}], "default": null, "title": "Conversation Id"}
                    },
                    "title": "clear_interruptedArguments",
                    "type": "object"
                },
            },
            {
                "name": "toggle_pin",
                "title": "手动置顶或取消置顶指定对话",
                "description": "在看板中手动置顶或取消置顶某个对话（不会在运行结束时被自动取消）。",
                "inputSchema": {
                    "properties": {
                        "conversation_id": {"title": "Conversation Id", "type": "string"},
                        "pinned": {"title": "Pinned", "type": "boolean"}
                    },
                    "required": ["conversation_id", "pinned"],
                    "title": "toggle_pinArguments",
                    "type": "object"
                },
                "_meta": app_only_meta,
            },
            {
                "name": "restore_all",
                "title": "还原插件自动置顶与状态圆点",
                "description": "取消所有由本插件自动设置的置顶并清除标题上的 🟢/🔵/🟡 状态圆点。",
                "inputSchema": {"properties": {}, "title": "restore_allArguments", "type": "object"},
            },
            {
                "name": "check_plugin_update",
                "title": "检查插件版本更新",
                "description": "检查 GitHub 仓库是否存在新版本，用于界面展示 NEW 徽标与更新摘要。",
                "inputSchema": {
                    "properties": {
                        "force": {"default": false, "title": "Force", "type": "boolean"}
                    },
                    "title": "check_plugin_updateArguments",
                    "type": "object"
                },
                "_meta": app_only_meta,
            },
            {
                "name": "apply_plugin_update",
                "title": "一键安装插件更新",
                "description": "从 GitHub 拉取最新版本并安全更新本地插件文件（保留 data/ 配置与日志）。",
                "inputSchema": {"properties": {}, "title": "apply_plugin_updateArguments", "type": "object"},
                "_meta": app_only_meta,
            }
        ]
    })
}

fn read_ui_html() -> Result<String, String> {
    let html_path = env::var("CONVERSATION_MONITOR_HTML")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| plugin_root().join("ui").join("app.html"));
    fs::read_to_string(&html_path).map_err(|e| format!("Failed to read {}: {e}", html_path.display()))
}

fn handle_tool_call(state: &SharedState, name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "open_conversation_monitor" => {
            state.mark_ui_active();
            state.wake();
            Ok(tool_result(state.get_cached_or_fresh(15.0)))
        }
        "get_monitor_snapshot" => {
            state.mark_ui_active();
            Ok(tool_result(state.get_cached_or_fresh(15.0)))
        }
        "sync_now" => {
            state.mark_ui_active();
            Ok(tool_result(state.refresh_snapshot(true, true)))
        }
        "set_monitor_config" => {
            let patch = ConfigPatch {
                auto_pin: args.get("auto_pin").and_then(|v| v.as_bool()),
                unpin_after_view: args.get("unpin_after_view").and_then(|v| v.as_bool()),
                title_badge: args.get("title_badge").and_then(|v| v.as_bool()),
                interrupted_badge: args.get("interrupted_badge").and_then(|v| v.as_bool()),
                interrupted_badge_pos: args
                    .get("interrupted_badge_pos")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                task_badge: args.get("task_badge").and_then(|v| v.as_bool()),
                auto_translate: args.get("auto_translate").and_then(|v| v.as_bool()),
                theme_mode: args
                    .get("theme_mode")
                    .and_then(|v| v.as_str())
                    .map(String::from),
            };
            let affects_sync = patch.affects_sync();
            let updated_cfg = update_config(Some(&state.data_dir), patch);
            let snap = if affects_sync {
                state.refresh_snapshot(false, false)
            } else {
                state.patch_cached_config(&updated_cfg)
            };
            Ok(tool_result(snap))
        }
        "translate_titles" => {
            let res = translate_all_titles(Some(&state.data_dir), 4);
            let mut snap = state.refresh_snapshot(false, false);
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("translateResult".into(), res.clone());
            }
            if !res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                let err = res.get("error").and_then(|v| v.as_str()).unwrap_or("未知错误");
                return Ok(json!({
                    "isError": true,
                    "content": [{"type": "text", "text": format!("汉化失败：{err}")}],
                    "structuredContent": snap,
                }));
            }
            let cnt = res.get("translated").and_then(|v| v.as_u64()).unwrap_or(0);
            let scanned = res.get("scanned").and_then(|v| v.as_u64()).unwrap_or(0);
            let msg = if cnt > 0 {
                let preview: Vec<String> = res
                    .get("items")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .take(5)
                            .map(|it| {
                                format!(
                                    "{} → {}",
                                    it.get("from").and_then(|v| v.as_str()).unwrap_or(""),
                                    it.get("to").and_then(|v| v.as_str()).unwrap_or("")
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                format!("已扫描 {scanned} 个对话，成功汉化 {cnt} 个英文标题：{}", preview.join("；"))
            } else {
                format!("已扫描 {scanned} 个对话，所有对话标题均已为中文。")
            };
            Ok(json!({
                "content": [{"type": "text", "text": msg}],
                "structuredContent": snap,
            }))
        }
        "clear_interrupted" => {
            let cid = args.get("conversation_id").and_then(|v| v.as_str());
            clear_interrupted(Some(&state.data_dir), cid);
            Ok(tool_result(state.refresh_snapshot(false, false)))
        }
        "toggle_pin" => {
            let cid = args
                .get("conversation_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Missing required parameter: conversation_id".to_string())?;
            let pinned = args
                .get("pinned")
                .and_then(|v| v.as_bool())
                .ok_or_else(|| "Missing required parameter: pinned".to_string())?;
            set_manual_pin(Some(&state.data_dir), cid, pinned)?;
            Ok(tool_result(state.refresh_snapshot(false, false)))
        }
        "restore_all" => {
            restore_all_managed(Some(&state.data_dir));
            Ok(tool_result(state.refresh_snapshot(false, false)))
        }
        "check_plugin_update" => {
            let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            let info = check_plugin_update(&state.data_dir, force);
            let cur_v = info.get("current_version").and_then(|v| v.as_str()).unwrap_or("");
            let lat_v = info.get("latest_version").and_then(|v| v.as_str()).unwrap_or("");
            let txt = if info.get("has_update").and_then(|v| v.as_bool()).unwrap_or(false) {
                format!("发现新版 v{lat_v}（当前 v{cur_v}）")
            } else {
                format!("当前版本 v{cur_v}")
            };
            Ok(json!({
                "content": [{"type": "text", "text": txt}],
                "structuredContent": info,
            }))
        }
        "apply_plugin_update" => {
            let res = apply_plugin_update(&state.data_dir);
            let is_err = !res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let txt = res
                .get("message")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| res.get("error").and_then(|v| v.as_str()))
                .unwrap_or("");
            Ok(json!({
                "isError": is_err,
                "content": [{"type": "text", "text": txt}],
                "structuredContent": res,
            }))
        }
        other => Err(format!("Unknown tool: {other}")),
    }
}

fn hook_udp_listener(state: Arc<SharedState>) {
    let sock = match UdpSocket::bind("127.0.0.1:0") {
        Ok(s) => s,
        Err(exc) => {
            log_msg(&state.data_dir, &format!("Hook UDP listener init error: {exc}"));
            return;
        }
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
    if let Ok(addr) = sock.local_addr() {
        state.udp_port.store(addr.port(), Ordering::Relaxed);
        save_notify_port(&state.data_dir, addr.port());
    }

    let mut buf = [0u8; 16384];
    while !state.stop.load(Ordering::Relaxed) {
        match sock.recv_from(&mut buf) {
            Ok((n, peer)) => {
                if state.stop.load(Ordering::Relaxed) {
                    break;
                }
                if n == 0 {
                    continue;
                }
                let _ = sock.send_to(b"ok", peer);
                if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&buf[..n]) {
                    if let Ok(mut q) = state.hook_events.lock() {
                        if q.len() < 128 {
                            q.push_back(Value::Object(map));
                        }
                    }
                }
                state.wake();
            }
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
}

fn background_poller(state: Arc<SharedState>) {
    let mut last_err = String::new();
    while !state.stop.load(Ordering::Relaxed) {
        let mut res = json!({});
        let mut handled_events = 0usize;
        let mut any_hook_ok = false;

        loop {
            let ev_opt = state
                .hook_events
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front());
            let Some(ev) = ev_opt else {
                break;
            };
            handled_events += 1;
            let ev_name = ev.get("event").and_then(|v| v.as_str()).unwrap_or("");
            let cid = ev
                .get("cid")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let term = ev
                .get("termination_reason")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let err = ev.get("error").and_then(|v| v.as_str()).unwrap_or("");
            let ev_res = process_hook_event(
                Some(&state.data_dir),
                ev_name,
                cid,
                term,
                err,
                ev.get("fully_idle"),
            );
            if ev_res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                any_hook_ok = true;
                if ev_res.get("changes").and_then(|v| v.as_u64()).unwrap_or(0) > 0 {
                    state.clear_snapshot_cache();
                }
                res = ev_res;
                last_err.clear();
            } else {
                state.clear_snapshot_cache();
                res = ev_res;
            }
        }

        if handled_events == 0 || !any_hook_ok || state.is_ui_active() {
            res = sync_all(Some(&state.data_dir), None, None, false, None, false);
            if res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                last_err.clear();
                if let Some(cached) = get_cached_snapshot(&state.data_dir, 30.0) {
                    state.adopt_snapshot(cached);
                }
            } else {
                state.clear_snapshot_cache();
                let err = res
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if err != last_err {
                    log_msg(&state.data_dir, &format!("Poller status: {err}"));
                    last_err = err;
                }
            }
        }

        let sync_ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        let interval = if res
            .get("has_pending")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            SETTLE_POLL_SEC
        } else if !sync_ok
            || res
                .get("has_active")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            || state.is_ui_active()
        {
            let st = load_state(&state.data_dir);
            st.config
                .poll_interval
                .max(5.0)
                .max(DEFAULT_ACTIVE_POLL_SEC.min(5.0))
        } else {
            DEFAULT_IDLE_POLL_SEC
        };

        state.wait_wake(Duration::from_secs_f64(interval));
    }
}

fn process_jsonrpc_message(state: &SharedState, req: &Value) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = req.get("params");

    // Notifications (no `id`) receive no response.
    let id = id?;

    let reply = match method {
        "initialize" => {
            let requested = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(|v| v.as_str())
                .unwrap_or(PROTOCOL_VERSION);
            let proto_ver = match requested {
                "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25" => requested,
                _ => PROTOCOL_VERSION,
            };
            let ver = if state.server_version.is_empty() {
                env!("CARGO_PKG_VERSION")
            } else {
                state.server_version.as_str()
            };
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": proto_ver,
                    "capabilities": {
                        "experimental": {},
                        "prompts": {"listChanged": false},
                        "resources": {"subscribe": false, "listChanged": false},
                        "tools": {"listChanged": false}
                    },
                    "serverInfo": {
                        "name": "conversation-monitor",
                        "version": ver,
                    }
                }
            })
        }
        "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        "tools/list" => json!({"jsonrpc": "2.0", "id": id, "result": tools_list_payload()}),
        "prompts/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"prompts": []}}),
        "resources/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "resources": [{
                    "name": "对话状态监控面板",
                    "uri": APP_URI,
                    "description": "展示实时运行状态、自动置顶与中断状态标识的交互式看板。",
                    "mimeType": "text/html;profile=mcp-app",
                    "_meta": {"ui": {"prefersBorder": false}}
                }]
            }
        }),
        "resources/read" => {
            let uri = params
                .and_then(|p| p.get("uri"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if uri != APP_URI {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32602, "message": format!("Unknown resource URI: {uri}")}
                })
            } else {
                match read_ui_html() {
                    Ok(html) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "contents": [{
                                "uri": APP_URI,
                                "mimeType": "text/html;profile=mcp-app",
                                "_meta": {"ui": {"prefersBorder": false}},
                                "text": html
                            }]
                        }
                    }),
                    Err(e) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32603, "message": e}
                    }),
                }
            }
        }
        "tools/call" => {
            let tool_name = params
                .and_then(|p| p.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let empty_obj = json!({});
            let tool_args = params
                .and_then(|p| p.get("arguments"))
                .unwrap_or(&empty_obj);
            match handle_tool_call(state, tool_name, tool_args) {
                Ok(res) => json!({"jsonrpc": "2.0", "id": id, "result": res}),
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "isError": true,
                        "content": [{"type": "text", "text": e}]
                    }
                }),
            }
        }
        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": format!("Method not found: {other}")}
        }),
    };
    Some(reply)
}

pub fn run_mcp_stdio(explicit_data_dir: Option<&Path>) {
    let data_dir = get_data_dir(explicit_data_dir);
    let server_version = if !boot_version().is_empty() {
        boot_version().to_string()
    } else {
        read_local_manifest(&plugin_root())
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let shared = SharedState::new(data_dir, server_version);

    let s_udp = Arc::clone(&shared);
    let udp_thread = thread::spawn(move || hook_udp_listener(s_udp));
    let s_poll = Arc::clone(&shared);
    let poll_thread = thread::spawn(move || background_poller(s_poll));

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(resp) = process_jsonrpc_message(&shared, &req) {
            if serde_json::to_writer(&mut out, &resp).is_ok() {
                let _ = out.write_all(b"\n");
                let _ = out.flush();
            }
        }
    }

    shared.stop.store(true, Ordering::Relaxed);
    shared.wake();
    shared.wake_udp();
    let _ = udp_thread.join();
    let deadline = Instant::now() + Duration::from_millis(1500);
    while !poll_thread.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    if poll_thread.is_finished() {
        let _ = poll_thread.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mcp_initialize_tools_and_resources_wire_shape() {
        let tmp = env::temp_dir().join(format!("cm_mcp_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let state = SharedState::new(tmp.clone(), "2.2.0".to_string());

        let init_resp = process_jsonrpc_message(
            &state,
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{}}}),
        )
        .unwrap();
        assert_eq!(init_resp["result"]["protocolVersion"], json!("2025-11-25"));
        assert_eq!(init_resp["result"]["serverInfo"]["name"], json!("conversation-monitor"));
        assert_eq!(init_resp["result"]["serverInfo"]["version"], json!("2.2.0"));

        // Notification produces None
        assert!(process_jsonrpc_message(
            &state,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .is_none());

        let tools_resp = process_jsonrpc_message(
            &state,
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        )
        .unwrap();
        let tools = tools_resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 10);
        assert_eq!(tools[0]["name"], json!("open_conversation_monitor"));
        assert_eq!(
            tools[0]["_meta"]["ui"]["resourceUri"],
            json!("ui://conversation-monitor/app.html")
        );

        let res_resp = process_jsonrpc_message(
            &state,
            &json!({"jsonrpc":"2.0","id":3,"method":"resources/list"}),
        )
        .unwrap();
        assert_eq!(
            res_resp["result"]["resources"][0]["mimeType"],
            json!("text/html;profile=mcp-app")
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
