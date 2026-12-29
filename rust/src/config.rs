use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const LOG_MAX_BYTES: u64 = 512 * 1024;
pub const STATE_TTL_SEC: f64 = 60.0;
pub const STOP_GRACE_SEC: f64 = 3.0;
pub const PENDING_SETTLE_SEC: f64 = 2.5;
pub const RECENT_TAIL_WINDOW_SEC: f64 = 86400.0;
pub const DEFAULT_ACTIVE_POLL_SEC: f64 = 10.0;
pub const DEFAULT_IDLE_POLL_SEC: f64 = 60.0;
pub const SETTLE_POLL_SEC: f64 = 3.0;
pub const UI_ACTIVE_WINDOW_SEC: f64 = 25.0;

pub fn is_running_state(s: &str) -> bool {
    s == "RUN_STATE_RUNNING"
}

pub fn is_cancelling_state(s: &str) -> bool {
    s == "RUN_STATE_CANCELLING"
}

pub fn is_active_state(s: &str) -> bool {
    is_running_state(s) || is_cancelling_state(s)
}

pub fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(p) = env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(p));
        }
        if let (Some(drive), Some(path)) = (env::var_os("HOMEDRIVE"), env::var_os("HOMEPATH")) {
            let mut buf = PathBuf::from(drive);
            buf.push(path);
            return Some(buf);
        }
    }
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn plugin_root() -> PathBuf {
    if let Ok(p) = env::var("CONVERSATION_MONITOR_ROOT") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            let name = parent
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if name == "bin" || name == "scripts" {
                if let Some(root) = parent.parent() {
                    return root.to_path_buf();
                }
            }
            return parent.to_path_buf();
        }
    }
    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn default_app_data_roots() -> Vec<PathBuf> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    let g = home.join(".gemini");
    vec![
        g.join("antigravity"),
        g.join("antigravity-ide"),
        g.join("antigravity-cli"),
    ]
}

pub fn default_app_storage_paths() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let roaming = env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|h| h.join("AppData").join("Roaming")));
        if let Some(base) = roaming {
            return vec![
                base.join("Antigravity").join("app_storage.json"),
                base.join("Antigravity IDE").join("app_storage.json"),
            ];
        }
        return Vec::new();
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = home_dir() {
            let support = home.join("Library").join("Application Support");
            return vec![
                support.join("Antigravity").join("app_storage.json"),
                support.join("Antigravity IDE").join("app_storage.json"),
            ];
        }
        return Vec::new();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let cfg_home = env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|h| h.join(".config")));
        if let Some(base) = cfg_home {
            return vec![
                base.join("Antigravity").join("app_storage.json"),
                base.join("Antigravity IDE").join("app_storage.json"),
            ];
        }
        Vec::new()
    }
}

#[cfg(windows)]
pub fn pid_alive(pid: i64) -> bool {
    if pid <= 0 || pid > u32::MAX as i64 {
        return false;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(
            dwDesiredAccess: u32,
            bInheritHandle: i32,
            dwProcessId: u32,
        ) -> *mut core::ffi::c_void;
        fn GetExitCodeProcess(hProcess: *mut core::ffi::c_void, lpExitCode: *mut u32) -> i32;
        fn CloseHandle(hObject: *mut core::ffi::c_void) -> i32;
        fn GetLastError() -> u32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const STILL_ACTIVE: u32 = 259;
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
        if handle.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        CloseHandle(handle);
        ok != 0 && exit_code == STILL_ACTIVE
    }
}

#[cfg(unix)]
pub fn pid_alive(pid: i64) -> bool {
    if pid <= 0 || pid > i32::MAX as i64 {
        return false;
    }
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let rc = unsafe { kill(pid as i32, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1)
}

#[cfg(not(any(windows, unix)))]
pub fn pid_alive(pid: i64) -> bool {
    pid > 0
}

pub fn atomic_write_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp = path.with_file_name(format!("{fname}.{}.tmp", std::process::id()));
    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    let mut last_err = None;
    for attempt in 0..5u32 {
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 4 {
                    thread::sleep(Duration::from_millis(20 * u64::from(attempt + 1)));
                }
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err.unwrap_or_else(|| std::io::Error::other("atomic rename failed")))
}

pub fn is_unexpanded_data_dir(raw: &str) -> bool {
    let s = raw.trim();
    s.is_empty()
        || s.contains("${PLUGIN_DATA}")
        || s.contains("$PLUGIN_DATA")
        || s.to_ascii_uppercase().contains("%PLUGIN_DATA%")
}

pub fn get_data_dir(explicit_dir: Option<&Path>) -> PathBuf {
    let resolved = if let Some(d) = explicit_dir
        .and_then(|p| p.to_str())
        .filter(|s| !is_unexpanded_data_dir(s))
    {
        PathBuf::from(d.trim())
    } else if let Ok(env_dir) = env::var("PLUGIN_DATA") {
        let trimmed = env_dir.trim();
        if !is_unexpanded_data_dir(trimmed) {
            PathBuf::from(trimmed)
        } else {
            detect_default_data_dir()
        }
    } else {
        detect_default_data_dir()
    };
    let _ = fs::create_dir_all(&resolved);
    resolved
}

fn detect_default_data_dir() -> PathBuf {
    let roots = default_app_data_roots();
    let mut existing_dir: Option<PathBuf> = None;
    for root in &roots {
        let candidate = root.join("plugin_data").join("conversation-monitor");
        if candidate.join("state.json").is_file() || candidate.join("notify_endpoint.json").is_file()
        {
            return candidate;
        }
        if existing_dir.is_none() && candidate.is_dir() {
            existing_dir = Some(candidate);
        }
    }
    if let Some(dir) = existing_dir {
        return dir;
    }
    plugin_root().join("data")
}

pub fn log_msg(data_dir: &Path, msg: &str) {
    let log_path = data_dir.join("monitor.log");
    if let Ok(meta) = fs::metadata(&log_path) {
        if meta.len() > LOG_MAX_BYTES {
            let backup = data_dir.join("monitor.log.old");
            let _ = fs::remove_file(&backup);
            let _ = fs::rename(&log_path, &backup);
        }
    }
    let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
    let line = format!("[{ts}] {msg}\n");
    if let Ok(mut fp) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = fp.write_all(line.as_bytes());
    }
}

pub struct StateLockGuard {
    file: File,
    locked: bool,
}

impl Drop for StateLockGuard {
    fn drop(&mut self) {
        if !self.locked {
            return;
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            #[repr(C)]
            struct Overlapped {
                internal: usize,
                internal_high: usize,
                offset: u32,
                offset_high: u32,
                h_event: *mut core::ffi::c_void,
            }
            #[link(name = "kernel32")]
            extern "system" {
                fn UnlockFileEx(
                    hFile: *mut core::ffi::c_void,
                    dwReserved: u32,
                    nNumberOfBytesToUnlockLow: u32,
                    nNumberOfBytesToUnlockHigh: u32,
                    lpOverlapped: *mut Overlapped,
                ) -> i32;
            }
            let mut ov = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: std::ptr::null_mut(),
            };
            unsafe {
                UnlockFileEx(self.file.as_raw_handle(), 0, 1, 0, &mut ov);
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            const LOCK_UN: i32 = 8;
            unsafe {
                flock(self.file.as_raw_fd(), LOCK_UN);
            }
        }
    }
}

pub fn acquire_state_lock(data_dir: &Path, timeout_sec: f64) -> Option<StateLockGuard> {
    let lock_path = data_dir.join("sync.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_sec.max(0.0));
    let mut locked = false;

    loop {
        let ok = try_lock_file(&file);
        if ok {
            locked = true;
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    if locked {
        Some(StateLockGuard { file, locked })
    } else {
        None
    }
}

#[cfg(windows)]
fn try_lock_file(file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut core::ffi::c_void,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            hFile: *mut core::ffi::c_void,
            dwFlags: u32,
            dwReserved: u32,
            nNumberOfBytesToLockLow: u32,
            nNumberOfBytesToLockHigh: u32,
            lpOverlapped: *mut Overlapped,
        ) -> i32;
    }
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    let mut ov = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        h_event: std::ptr::null_mut(),
    };
    unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut ov,
        ) != 0
    }
}

#[cfg(unix)]
fn try_lock_file(file: &File) -> bool {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) == 0 }
}

fn default_theme_mode() -> String {
    "auto".to_string()
}

pub fn normalize_theme_mode(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" | "system" | "host" => Some("auto"),
        "dark" | "night" => Some("dark"),
        "light" | "day" => Some("light"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MonitorConfig {
    pub auto_pin: bool,
    pub unpin_after_view: bool,
    pub title_badge: bool,
    pub running_prefix: String,
    pub interrupted_badge: bool,
    pub interrupted_symbol: String,
    pub interrupted_badge_pos: String,
    pub task_badge: bool,
    pub task_symbol: String,
    pub auto_translate: bool,
    pub poll_interval: f64,
    #[serde(default = "default_theme_mode")]
    pub theme_mode: String,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            auto_pin: true,
            unpin_after_view: true,
            title_badge: true,
            running_prefix: "🟢 ".to_string(),
            interrupted_badge: true,
            interrupted_symbol: "🟡".to_string(),
            interrupted_badge_pos: "left".to_string(),
            task_badge: true,
            task_symbol: "🔵".to_string(),
            auto_translate: true,
            poll_interval: DEFAULT_ACTIVE_POLL_SEC,
            theme_mode: default_theme_mode(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MonitorState {
    pub config: MonitorConfig,
    pub managed_pins: Vec<String>,
    pub pin_watch: BTreeMap<String, Value>,
    pub managed_titles: BTreeMap<String, Value>,
    pub active_runs: BTreeMap<String, String>,
    pub stop_grace: BTreeMap<String, f64>,
    pub interrupted: BTreeMap<String, Value>,
    pub dismissed_interruptions: BTreeMap<String, String>,
    pub clean_stop: BTreeMap<String, f64>,
    pub user_canceled: BTreeMap<String, f64>,
    pub pending_interrupt_check: BTreeMap<String, f64>,
    pub last_sync_at: Option<String>,
}

fn as_bool_or(v: Option<&Value>, default: bool) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        _ => default,
    }
}

fn parse_string_map(v: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(Value::Object(obj)) = v {
        for (k, val) in obj {
            if let Some(s) = val.as_str() {
                out.insert(k.clone(), s.to_string());
            }
        }
    }
    out
}

fn parse_f64_map(v: Option<&Value>) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    if let Some(Value::Object(obj)) = v {
        for (k, val) in obj {
            if let Some(num) = val.as_f64() {
                out.insert(k.clone(), num);
            }
        }
    }
    out
}

fn parse_value_map(v: Option<&Value>) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    if let Some(Value::Object(obj)) = v {
        for (k, val) in obj {
            out.insert(k.clone(), val.clone());
        }
    }
    out
}

pub fn load_state(data_dir: &Path) -> MonitorState {
    let state_path = data_dir.join("state.json");
    if !state_path.exists() {
        return MonitorState::default();
    }
    load_state_uncached(data_dir, &state_path)
}

fn load_state_uncached(data_dir: &Path, state_path: &Path) -> MonitorState {
    let raw_str = match fs::read_to_string(state_path) {
        Ok(s) => s,
        Err(e) => {
            log_msg(data_dir, &format!("Failed to load state.json: {e}"));
            return MonitorState::default();
        }
    };
    let raw: Value = match serde_json::from_str(&raw_str) {
        Ok(v) => v,
        Err(e) => {
            log_msg(data_dir, &format!("Failed to load state.json: {e}"));
            return MonitorState::default();
        }
    };
    let Some(obj) = raw.as_object() else {
        return MonitorState::default();
    };

    let mut state = MonitorState::default();
    if let Some(Value::Object(cfg_obj)) = obj.get("config") {
        let def = MonitorConfig::default();
        state.config.auto_pin = as_bool_or(cfg_obj.get("auto_pin"), def.auto_pin);
        state.config.unpin_after_view = as_bool_or(cfg_obj.get("unpin_after_view"), def.unpin_after_view);
        state.config.title_badge = as_bool_or(cfg_obj.get("title_badge"), def.title_badge);
        if let Some(s) = cfg_obj.get("running_prefix").and_then(|v| v.as_str()) {
            state.config.running_prefix = s.to_string();
        }
        state.config.interrupted_badge = as_bool_or(cfg_obj.get("interrupted_badge"), def.interrupted_badge);
        if let Some(s) = cfg_obj.get("interrupted_symbol").and_then(|v| v.as_str()) {
            state.config.interrupted_symbol = s.to_string();
        }
        if let Some(s) = cfg_obj.get("interrupted_badge_pos").and_then(|v| v.as_str()) {
            if s == "left" || s == "right" {
                state.config.interrupted_badge_pos = s.to_string();
            }
        }
        state.config.task_badge = as_bool_or(cfg_obj.get("task_badge"), def.task_badge);
        if let Some(s) = cfg_obj.get("task_symbol").and_then(|v| v.as_str()) {
            state.config.task_symbol = s.to_string();
        }
        state.config.auto_translate = as_bool_or(cfg_obj.get("auto_translate"), def.auto_translate);
        if let Some(s) = cfg_obj.get("theme_mode").and_then(|v| v.as_str()) {
            if let Some(norm) = normalize_theme_mode(s) {
                state.config.theme_mode = norm.to_string();
            }
        }

        let raw_poll = cfg_obj
            .get("poll_interval")
            .and_then(|v| v.as_f64())
            .unwrap_or(DEFAULT_ACTIVE_POLL_SEC);
        state.config.poll_interval = if raw_poll <= 3.0 {
            DEFAULT_ACTIVE_POLL_SEC
        } else {
            raw_poll.clamp(5.0, 120.0)
        };
    }

    if let Some(Value::Array(arr)) = obj.get("managed_pins") {
        let mut seen = HashSet::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                if seen.insert(s.to_string()) {
                    state.managed_pins.push(s.to_string());
                }
            }
        }
    }

    state.pin_watch = parse_value_map(obj.get("pin_watch"));
    state.managed_titles = parse_value_map(obj.get("managed_titles"));
    state.active_runs = parse_string_map(obj.get("active_runs"));
    state.stop_grace = parse_f64_map(obj.get("stop_grace"));
    state.interrupted = parse_value_map(obj.get("interrupted"));
    state.dismissed_interruptions = parse_string_map(obj.get("dismissed_interruptions"));
    state.clean_stop = parse_f64_map(obj.get("clean_stop"));
    state.user_canceled = parse_f64_map(obj.get("user_canceled"));
    state.pending_interrupt_check = parse_f64_map(obj.get("pending_interrupt_check"));
    state.last_sync_at = obj
        .get("last_sync_at")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    state
}

fn canonicalize_json(val: Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k, canonicalize_json(v));
            }
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.into_iter().map(canonicalize_json).collect()),
        other => other,
    }
}

pub fn state_digest(state: &MonitorState) -> String {
    let mut val = serde_json::to_value(state).unwrap_or(Value::Null);
    if let Value::Object(ref mut obj) = val {
        obj.remove("last_sync_at");
    }
    let canonical = canonicalize_json(val);
    serde_json::to_string(&canonical).unwrap_or_default()
}

pub fn save_state(data_dir: &Path, state: &MonitorState) {
    let state_path = data_dir.join("state.json");
    if let Ok(json_str) = serde_json::to_string_pretty(state) {
        if let Err(e) = atomic_write_file(&state_path, json_str.as_bytes()) {
            log_msg(data_dir, &format!("Failed to save state.json: {e}"));
        }
    }
}

pub fn save_state_if_changed(
    data_dir: &Path,
    state: &MonitorState,
    prev_digest: Option<&str>,
) -> bool {
    let state_path = data_dir.join("state.json");
    if let Some(prev) = prev_digest {
        if state_path.exists() && state_digest(state) == prev {
            return false;
        }
    }
    save_state(data_dir, state);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_unexpanded_data_dir_guard() {
        assert!(is_unexpanded_data_dir(""));
        assert!(is_unexpanded_data_dir("   "));
        assert!(is_unexpanded_data_dir("${PLUGIN_DATA}"));
        assert!(is_unexpanded_data_dir("${PLUGIN_DATA}/sub"));
        assert!(is_unexpanded_data_dir("$PLUGIN_DATA"));
        assert!(is_unexpanded_data_dir("%PLUGIN_DATA%"));
        assert!(is_unexpanded_data_dir("%plugin_data%\\cache"));
        assert!(!is_unexpanded_data_dir("C:\\Users\\demo\\plugin_data\\conversation-monitor"));
    }
}
