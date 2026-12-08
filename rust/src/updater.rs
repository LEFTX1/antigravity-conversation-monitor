use crate::config::{home_dir, log_msg, now_unix_f64, plugin_root};
use crate::proxy::build_external_agent;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};
use zip::ZipArchive;

pub const DEFAULT_REPO_SLUG: &str = "LEFTX1/antigravity-conversation-monitor";
pub const DEFAULT_BRANCH: &str = "main";
pub const MCP_SERVER_NAME: &str = "conversation-monitor_status";
pub const UPDATE_CACHE_FILENAME: &str = "update_check.json";
const CACHE_TTL_SEC: f64 = 6.0 * 3600.0;

const MANAGED_TOP_FILES: &[&str] = &[
    "plugin.json",
    "README.md",
    "LICENSE",
    "mcp_config.json",
    "hooks.json",
];
const MANAGED_DIRS: &[&str] = &["bin", "docs", "rust", "scripts", "skills", "ui"];
const STALE_PRUNE_EXTS: &[&str] = &[".py", ".js", ".css", ".html", ".md", ".svg", ".json", ".exe"];

fn semver_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*v?(\d+)(?:\.(\d+))?(?:\.(\d+))?(.*)$").unwrap())
}

fn github_slug_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"github\.com[:/]([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+?)(?:\.git|/.*)?$").unwrap()
    })
}

fn changelog_heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^##\s+\[?v?([^\]\s]+)\]?").unwrap())
}

pub fn parse_semver(ver: Option<&str>) -> ((u64, u64, u64), u8, String) {
    let raw = ver.unwrap_or("").trim();
    let Some(caps) = semver_re().captures(raw) else {
        return ((0, 0, 0), 0, raw.to_string());
    };
    let major = caps.get(1).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
    let minor = caps.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
    let patch = caps.get(3).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
    let tail = caps.get(4).map(|m| m.as_str().trim()).unwrap_or("");
    if let Some(stripped) = tail.strip_prefix('-') {
        ((major, minor, patch), 0, stripped.to_string())
    } else {
        ((major, minor, patch), 1, tail.to_string())
    }
}

pub fn is_newer_version(remote_ver: Option<&str>, local_ver: Option<&str>) -> bool {
    let Some(rv) = remote_ver.filter(|s| !s.trim().is_empty()) else {
        return false;
    };
    parse_semver(Some(rv)) > parse_semver(local_ver)
}

pub fn extract_github_slug(repo_field: Option<&Value>, homepage: &str, fallback: &str) -> String {
    let mut candidates = Vec::new();
    match repo_field {
        Some(Value::Object(obj)) => {
            if let Some(u) = obj.get("url").and_then(|v| v.as_str()) {
                candidates.push(u.to_string());
            }
        }
        Some(Value::String(s)) => candidates.push(s.clone()),
        _ => {}
    }
    if !homepage.is_empty() {
        candidates.push(homepage.to_string());
    }
    for item in candidates {
        if let Some(caps) = github_slug_re().captures(item.trim()) {
            let mut slug = caps[1].trim_end_matches('/').to_string();
            if let Some(stripped) = slug.strip_suffix(".git") {
                slug = stripped.to_string();
            }
            return slug;
        }
    }
    fallback.to_string()
}

pub fn read_local_manifest(root: &Path) -> Map<String, Value> {
    let path = root.join("plugin.json");
    let Ok(raw_bytes) = fs::read(path) else {
        return Map::new();
    };
    let text = String::from_utf8_lossy(&raw_bytes);
    let trimmed = text.trim_start_matches('\u{feff}');
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(obj)) => obj,
        _ => Map::new(),
    }
}

pub fn boot_version() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| {
        read_local_manifest(&plugin_root())
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    })
}

#[cfg(windows)]
fn pid_alive(pid: i64) -> bool {
    if pid <= 0 || pid > u32::MAX as i64 {
        return false;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> *mut core::ffi::c_void;
        fn GetExitCodeProcess(hProcess: *mut core::ffi::c_void, lpExitCode: *mut u32) -> i32;
        fn CloseHandle(hObject: *mut core::ffi::c_void) -> i32;
        fn GetLastError() -> u32;
    }
    unsafe {
        let handle = OpenProcess(0x1000, 0, pid as u32);
        if handle.is_null() {
            return GetLastError() == 5;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        CloseHandle(handle);
        ok != 0 && exit_code == 259
    }
}

#[cfg(unix)]
fn pid_alive(pid: i64) -> bool {
    if pid <= 0 || pid > i32::MAX as i64 {
        return false;
    }
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let rc = unsafe { kill(pid as i32, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(1)
}

fn discover_ls_endpoint(data_dir: Option<&Path>) -> Option<(String, String)> {
    let mut candidates: Vec<(String, String)> = Vec::new();
    let env_addr = env::var("ANTIGRAVITY_LS_ADDRESS")
        .unwrap_or_default()
        .trim()
        .replace("localhost:", "127.0.0.1:");
    let env_csrf = env::var("ANTIGRAVITY_CSRF_TOKEN")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !env_addr.is_empty() && !env_csrf.is_empty() {
        candidates.push((env_addr, env_csrf));
    }

    if let Some(dd) = data_dir {
        let hint_path = dd.join("ls_endpoint.json");
        if let Ok(raw) = fs::read_to_string(hint_path) {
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
                if !h_addr.is_empty() && !h_csrf.is_empty() {
                    candidates.push((h_addr, h_csrf));
                }
            }
        }
    }

    if let Some(home) = home_dir() {
        let mut daemon_files: Vec<(SystemTime, PathBuf)> = Vec::new();
        for sub in ["antigravity", "antigravity-ide"] {
            let ddir = home.join(".gemini").join(sub).join("daemon");
            if let Ok(entries) = fs::read_dir(ddir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.extension().and_then(|s| s.to_str()) == Some("json") {
                        let mtime = entry
                            .metadata()
                            .and_then(|m| m.modified())
                            .unwrap_or(SystemTime::UNIX_EPOCH);
                        daemon_files.push((mtime, p));
                    }
                }
            }
        }
        daemon_files.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, fp) in daemon_files.into_iter().take(12) {
            if let Ok(raw) = fs::read_to_string(fp) {
                if let Ok(info) = serde_json::from_str::<Value>(&raw) {
                    let port = info.get("httpPort").and_then(|v| v.as_u64());
                    let csrf = info.get("csrfToken").and_then(|v| v.as_str());
                    let pid = info.get("pid").and_then(|v| v.as_i64()).unwrap_or(-1);
                    if let (Some(port), Some(csrf)) = (port, csrf) {
                        if !csrf.is_empty() && pid_alive(pid) {
                            candidates.push((format!("127.0.0.1:{port}"), csrf.to_string()));
                        }
                    }
                }
            }
        }
    }

    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_millis(600))
        .build();
    let mut seen = HashSet::new();
    for (addr, csrf) in candidates {
        if !seen.insert((addr.clone(), csrf.clone())) {
            continue;
        }
        if let Ok(resp) = agent.get(&format!("http://{addr}/healthz")).call() {
            if resp.status() == 200 {
                return Some((addr, csrf));
            }
        }
    }
    None
}

pub fn schedule_mcp_server_refresh(
    server_name: &str,
    data_dir: Option<&Path>,
    delay_sec: f64,
) -> bool {
    let Some((addr, csrf)) = discover_ls_endpoint(data_dir) else {
        return false;
    };
    let Ok(exe) = env::current_exe() else {
        return false;
    };
    let mut cmd = Command::new(exe);
    cmd.args([
        "--delayed-refresh",
        &format!("{:.2}", delay_sec.max(0.1)),
        &addr,
        &csrf,
        server_name,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    cmd.spawn().is_ok()
}

pub fn extract_changelog_section(changelog_text: &str, target_version: &str) -> String {
    if changelog_text.is_empty() {
        return String::new();
    }
    let mut blocks: Vec<(String, Vec<String>)> = Vec::new();
    let mut cur_ver = String::new();
    let mut cur_lines: Vec<String> = Vec::new();
    for line in changelog_text.lines() {
        if let Some(caps) = changelog_heading_re().captures(line.trim()) {
            if !cur_ver.is_empty() || !cur_lines.is_empty() {
                blocks.push((cur_ver, cur_lines));
            }
            cur_ver = caps[1].to_string();
            cur_lines = Vec::new();
        } else if !cur_ver.is_empty() {
            cur_lines.push(line.to_string());
        }
    }
    if !cur_ver.is_empty() || !cur_lines.is_empty() {
        blocks.push((cur_ver, cur_lines));
    }

    let target_clean = target_version.trim_start_matches('v');
    let mut picked: Vec<String> = Vec::new();
    for (ver, body) in &blocks {
        if !target_clean.is_empty() && ver.trim_start_matches('v') == target_clean {
            picked = body.clone();
            break;
        }
    }
    if picked.is_empty() && !blocks.is_empty() {
        picked = blocks[0].1.clone();
    }

    let mut trimmed: Vec<String> = Vec::new();
    let mut prev_blank = true;
    for raw in picked {
        let ln = raw.trim_end().to_string();
        if ln.trim().is_empty() {
            if !prev_blank {
                trimmed.push(String::new());
            }
            prev_blank = true;
        } else {
            trimmed.push(ln);
            prev_blank = false;
        }
    }
    while trimmed.last().map(|s| s.is_empty()).unwrap_or(false) {
        trimmed.pop();
    }

    let max_lines = 40usize;
    let max_chars = 2400usize;
    let mut out_lines: Vec<String> = Vec::new();
    let mut total_chars = 0usize;
    let mut truncated = false;
    for ln in trimmed {
        if out_lines.len() >= max_lines {
            truncated = true;
            break;
        }
        let ln_chars = ln.chars().count();
        let add_len = ln_chars + usize::from(!out_lines.is_empty());
        if total_chars + add_len > max_chars {
            if out_lines.is_empty() {
                let prefix: String = ln.chars().take(max_chars - 1).collect();
                out_lines.push(format!("{}…", prefix.trim_end()));
            }
            truncated = true;
            break;
        }
        out_lines.push(ln);
        total_chars += add_len;
    }

    if truncated && !out_lines.is_empty() && !out_lines.last().unwrap().ends_with('…') {
        out_lines.push("- …".to_string());
    }
    out_lines.join("\n").trim_end().to_string()
}

fn default_fetch_text(url: &str, timeout_sec: f64) -> Result<String, String> {
    let agent = build_external_agent(Duration::from_secs_f64(timeout_sec.max(1.0)));
    let resp = agent
        .get(url)
        .set("User-Agent", "Antigravity-Conversation-Monitor-Updater/1.0")
        .set("Cache-Control", "no-cache")
        .set("Pragma", "no-cache")
        .call()
        .map_err(|e| e.to_string())?;
    let body = resp.into_string().map_err(|e| e.to_string())?;
    Ok(body.trim_start_matches('\u{feff}').to_string())
}

fn default_download_file(url: &str, dest_path: &Path, timeout_sec: f64) -> Result<(), String> {
    let agent = build_external_agent(Duration::from_secs_f64(timeout_sec.max(2.0)));
    let resp = agent
        .get(url)
        .set("User-Agent", "Antigravity-Conversation-Monitor-Updater/1.0")
        .call()
        .map_err(|e| e.to_string())?;
    let mut reader = resp.into_reader();
    let mut out = File::create(dest_path).map_err(|e| e.to_string())?;
    io::copy(&mut reader, &mut out).map_err(|e| e.to_string())?;
    Ok(())
}

fn commands_for_slug(slug: &str, branch: &str) -> Value {
    json!({
        "windows": format!("irm https://raw.githubusercontent.com/{slug}/{branch}/scripts/install.ps1 | iex"),
        "unix": format!("curl -fsSL https://raw.githubusercontent.com/{slug}/{branch}/scripts/install.sh | bash"),
        "agy": format!("agy plugin install https://github.com/{slug}"),
    })
}

fn read_cache(data_dir: &Path) -> Map<String, Value> {
    let path = data_dir.join(UPDATE_CACHE_FILENAME);
    if let Ok(raw) = fs::read_to_string(path) {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) {
            return obj;
        }
    }
    Map::new()
}

fn write_cache(data_dir: &Path, payload: &Value) {
    let _ = fs::create_dir_all(data_dir);
    let path = data_dir.join(UPDATE_CACHE_FILENAME);
    let tmp = data_dir.join(format!("{UPDATE_CACHE_FILENAME}.{}.tmp", std::process::id()));
    if let Ok(text) = serde_json::to_string_pretty(payload) {
        if fs::write(&tmp, text.as_bytes()).is_ok() {
            let _ = fs::rename(&tmp, &path);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    let ca = fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    ca == cb
}

pub fn check_plugin_update_with<F>(
    data_dir: &Path,
    force: bool,
    timeout_sec: f64,
    root: &Path,
    boot_ver_override: Option<&str>,
    mut fetch_text: F,
) -> Value
where
    F: FnMut(&str, f64) -> Result<String, String>,
{
    let manifest = read_local_manifest(root);
    let local_ver = manifest
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("0.0.0")
        .trim()
        .to_string();
    let effective_boot: Option<String> = match boot_ver_override {
        Some(v) => Some(v.to_string()),
        None if paths_equal(root, &plugin_root()) => Some(boot_version().to_string()),
        None => None,
    };
    let homepage = manifest.get("homepage").and_then(|v| v.as_str()).unwrap_or("");
    let slug = extract_github_slug(manifest.get("repository"), homepage, DEFAULT_REPO_SLUG);
    let repo_url = format!("https://github.com/{slug}");
    let release_url = format!("{repo_url}/releases");
    let is_git = root.join(".git").is_dir();
    let install_mode = if is_git { "git" } else { "zip" };
    let cmds = commands_for_slug(&slug, DEFAULT_BRANCH);

    let cached = read_cache(data_dir);
    let now = now_unix_f64();
    let cur_pid = std::process::id() as i64;
    let applied_pid = cached
        .get("applied_by_pid")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let mut pending_ver = cached
        .get("pending_restart_version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !pending_ver.is_empty() {
        if applied_pid != 0 && applied_pid != cur_pid {
            pending_ver.clear();
        } else if applied_pid == 0 && !is_newer_version(Some(&pending_ver), Some(&local_ver)) {
            pending_ver.clear();
        }
    }
    if let Some(ref eb) = effective_boot {
        if !eb.is_empty() && !local_ver.is_empty() && eb != &local_ver {
            pending_ver = local_ver.clone();
        }
    }

    let cached_at = cached
        .get("checked_at_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
        / 1000.0;
    let cached_ok = cached.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    let cached_cur_ver = cached
        .get("current_version")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let cached_notes = cached
        .get("release_notes")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let cached_chg_v = cached
        .get("changelog_v")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let boot_differs = effective_boot
        .as_ref()
        .map(|eb| !eb.is_empty() && eb != &local_ver)
        .unwrap_or(false);

    if !force
        && cached_ok
        && cached_cur_ver == local_ver
        && cached_at > 0.0
        && (now - cached_at) < CACHE_TTL_SEC
        && (cached_notes.is_empty() || cached_chg_v == 2)
        && !boot_differs
    {
        let mut out = cached.clone();
        out.insert("from_cache".into(), json!(true));
        out.insert("install_mode".into(), json!(install_mode));
        out.insert("commands".into(), cmds);
        let out_val = Value::Object(out.clone());
        if pending_ver.is_empty()
            && out
                .get("restart_required")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        {
            out.insert("restart_required".into(), json!(false));
            out.insert("pending_restart_version".into(), json!(""));
            out.remove("applied_by_pid");
            let updated = Value::Object(out);
            write_cache(data_dir, &updated);
            return updated;
        }
        return out_val;
    }

    if !pending_ver.is_empty() && !force {
        return json!({
            "ok": true,
            "current_version": effective_boot.as_deref().filter(|s| !s.is_empty()).unwrap_or(&local_ver),
            "latest_version": pending_ver,
            "has_update": false,
            "restart_required": true,
            "pending_restart_version": pending_ver,
            "checked_at_ms": cached.get("checked_at_ms").and_then(|v| v.as_i64()).unwrap_or((now * 1000.0) as i64),
            "repo_url": repo_url,
            "release_url": release_url,
            "release_notes": cached_notes,
            "install_mode": install_mode,
            "commands": cmds,
            "from_cache": true,
            "error": "",
        });
    }

    let bust = if force {
        format!("?t={}", (now / 60.0) as i64)
    } else {
        String::new()
    };
    let remote_manifest_url =
        format!("https://raw.githubusercontent.com/{slug}/{DEFAULT_BRANCH}/plugin.json{bust}");

    let mut try_check = || -> Result<Value, String> {
        let raw_json = fetch_text(&remote_manifest_url, timeout_sec)?;
        let remote_manifest: Value =
            serde_json::from_str(&raw_json).map_err(|e| e.to_string())?;
        let remote_ver = remote_manifest
            .get("version")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "远端 plugin.json 缺少 version 字段".to_string())?;

        let effective_local = if !pending_ver.is_empty()
            && is_newer_version(Some(&pending_ver), Some(&local_ver))
        {
            pending_ver.clone()
        } else {
            local_ver.clone()
        };
        let has_update = is_newer_version(Some(&remote_ver), Some(&effective_local));

        let cached_latest = cached
            .get("latest_version")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let mut notes = if cached_latest == remote_ver {
            cached_notes.to_string()
        } else {
            String::new()
        };
        if has_update || force || notes.is_empty() || cached_chg_v != 2 {
            for rel in ["docs/CHANGELOG.md", "CHANGELOG.md"] {
                let ch_url =
                    format!("https://raw.githubusercontent.com/{slug}/{DEFAULT_BRANCH}/{rel}{bust}");
                if let Ok(ch_raw) = fetch_text(&ch_url, timeout_sec) {
                    let parsed = extract_changelog_section(&ch_raw, &remote_ver);
                    if !parsed.is_empty() {
                        notes = parsed;
                        break;
                    }
                }
            }
        }

        let res = json!({
            "ok": true,
            "current_version": local_ver,
            "latest_version": remote_ver,
            "has_update": has_update,
            "restart_required": !pending_ver.is_empty() && !has_update,
            "pending_restart_version": if !has_update { pending_ver.as_str() } else { "" },
            "applied_by_pid": if !pending_ver.is_empty() && !has_update && applied_pid == cur_pid { cur_pid } else { 0 },
            "checked_at_ms": (now * 1000.0) as i64,
            "repo_url": repo_url,
            "release_url": release_url,
            "release_notes": notes,
            "changelog_v": 2,
            "install_mode": install_mode,
            "commands": cmds,
            "from_cache": false,
            "error": "",
        });
        write_cache(data_dir, &res);
        Ok(res)
    };

    match try_check() {
        Ok(res) => res,
        Err(exc) => {
            let err_msg = format!("检查更新失败：{exc}");
            log_msg(data_dir, &err_msg);
            let fallback_latest = cached
                .get("latest_version")
                .and_then(|v| v.as_str())
                .unwrap_or(&local_ver)
                .to_string();
            let fallback_has = cached
                .get("has_update")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                && cached_cur_ver == local_ver
                && pending_ver.is_empty();
            json!({
                "ok": false,
                "current_version": local_ver,
                "latest_version": if !pending_ver.is_empty() { pending_ver } else { fallback_latest },
                "has_update": fallback_has,
                "restart_required": false,
                "pending_restart_version": "",
                "checked_at_ms": cached.get("checked_at_ms").and_then(|v| v.as_i64()).unwrap_or((now * 1000.0) as i64),
                "repo_url": repo_url,
                "release_url": release_url,
                "release_notes": cached_notes,
                "install_mode": install_mode,
                "commands": cmds,
                "from_cache": false,
                "error": err_msg,
            })
        }
    }
}

pub fn check_plugin_update(data_dir: &Path, force: bool) -> Value {
    check_plugin_update_with(data_dir, force, 5.0, &plugin_root(), None, default_fetch_text)
}

fn safe_extract_zip(zip_path: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(dest_dir).map_err(|e| e.to_string())?;
    let file = File::open(zip_path).map_err(|e| e.to_string())?;
    let mut archive = ZipArchive::new(file).map_err(|e| e.to_string())?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name().to_string();
        let rel = Path::new(&name);
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
        {
            return Err(format!("不安全的压缩包路径: {name}"));
        }
        let target = dest_dir.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&target).map_err(|e| e.to_string())?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut outfile = File::create(&target).map_err(|e| e.to_string())?;
            io::copy(&mut entry, &mut outfile).map_err(|e| e.to_string())?;
        }
    }

    for entry in fs::read_dir(dest_dir).map_err(|e| e.to_string())?.flatten() {
        let sub = entry.path();
        if sub.is_dir() && sub.join("plugin.json").is_file() {
            return Ok(sub);
        }
    }
    Err("更新包缺少 plugin.json".to_string())
}

fn atomic_copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dst.with_file_name(format!(
        "{}.{}.upd.tmp",
        dst.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    fs::copy(src, &tmp)?;
    match fs::rename(&tmp, dst) {
        Ok(()) => Ok(()),
        Err(err) => {
            // On Windows, a running .exe cannot be overwritten directly, but CAN be renamed aside first.
            let old = dst.with_file_name(format!(
                "{}.old",
                dst.file_name().and_then(|n| n.to_str()).unwrap_or("file")
            ));
            let _ = fs::remove_file(&old);
            if dst.exists() && fs::rename(dst, &old).is_ok() {
                if let Err(e2) = fs::rename(&tmp, dst) {
                    let _ = fs::rename(&old, dst);
                    let _ = fs::remove_file(&tmp);
                    return Err(e2);
                }
                return Ok(());
            }
            let _ = fs::remove_file(&tmp);
            Err(err)
        }
    }
}

fn collect_files_recursive(base: &Path, cur: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(cur) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            if matches!(
                name.as_str(),
                "__pycache__" | "node_modules" | ".pytest_cache" | "target"
            ) {
                continue;
            }
            collect_files_recursive(base, &path, out);
        } else if path.is_file() && !name.ends_with(".pyc") {
            if let Ok(rel) = path.strip_prefix(base) {
                out.push(rel.to_path_buf());
            }
        }
    }
}

fn sync_managed_tree(src_root: &Path, dst_root: &Path) -> io::Result<()> {
    for fname in MANAGED_TOP_FILES {
        let src_file = src_root.join(fname);
        if src_file.is_file() {
            atomic_copy_file(&src_file, &dst_root.join(fname))?;
        }
    }
    for dname in MANAGED_DIRS {
        let src_dir = src_root.join(dname);
        if !src_dir.is_dir() {
            continue;
        }
        let dst_dir = dst_root.join(dname);
        let mut src_rels = Vec::new();
        collect_files_recursive(&src_dir, &src_dir, &mut src_rels);
        let expected: HashSet<PathBuf> = src_rels.iter().cloned().collect();
        for rel in &src_rels {
            atomic_copy_file(&src_dir.join(rel), &dst_dir.join(rel))?;
        }
        if dst_dir.is_dir() {
            let mut dst_rels = Vec::new();
            collect_files_recursive(&dst_dir, &dst_dir, &mut dst_rels);
            for rel in dst_rels {
                let s = rel.to_string_lossy();
                if STALE_PRUNE_EXTS.iter().any(|ext| s.ends_with(ext)) && !expected.contains(&rel) {
                    let _ = fs::remove_file(dst_dir.join(rel));
                }
            }
        }
    }
    Ok(())
}

pub fn apply_plugin_update_with<D, R>(
    data_dir: &Path,
    timeout_sec: f64,
    root: &Path,
    mut download_file: D,
    auto_refresh: bool,
    mut refresh_fn: R,
) -> Value
where
    D: FnMut(&str, &Path, f64) -> Result<(), String>,
    R: FnMut(&str, Option<&Path>) -> bool,
{
    let manifest = read_local_manifest(root);
    let prev_ver = manifest
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("0.0.0")
        .trim()
        .to_string();
    let homepage = manifest.get("homepage").and_then(|v| v.as_str()).unwrap_or("");
    let slug = extract_github_slug(manifest.get("repository"), homepage, DEFAULT_REPO_SLUG);
    let repo_url = format!("https://github.com/{slug}");
    let cmds = commands_for_slug(&slug, DEFAULT_BRANCH);
    let is_git = root.join(".git").is_dir();

    if is_git {
        let mut st_cmd = Command::new("git");
        st_cmd.args([
            "-C",
            &root.to_string_lossy(),
            "status",
            "--porcelain",
            "--untracked-files=no",
        ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            st_cmd.creation_flags(0x0800_0000);
        }
        if let Ok(out) = st_cmd.output() {
            if out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty() {
                return json!({
                    "ok": false,
                    "needs_manual": true,
                    "current_version": prev_ver,
                    "repo_url": repo_url,
                    "commands": cmds,
                    "error": "检测到本地 Git 仓库存在未提交改动，请先提交或使用 git pull 手动同步。",
                });
            }
        }
        let mut pull_cmd = Command::new("git");
        pull_cmd.args([
            "-C",
            &root.to_string_lossy(),
            "pull",
            "--ff-only",
            "origin",
            DEFAULT_BRANCH,
        ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            pull_cmd.creation_flags(0x0800_0000);
        }
        match pull_cmd.output() {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let err2 = if err.is_empty() {
                    String::from_utf8_lossy(&out.stdout).trim().to_string()
                } else {
                    err
                };
                return json!({
                    "ok": false,
                    "needs_manual": true,
                    "current_version": prev_ver,
                    "repo_url": repo_url,
                    "commands": cmds,
                    "error": format!("Git 拉取更新失败：{}", if err2.is_empty() { "git pull 失败" } else { &err2 }),
                });
            }
            Err(e) => {
                return json!({
                    "ok": false,
                    "needs_manual": true,
                    "current_version": prev_ver,
                    "repo_url": repo_url,
                    "commands": cmds,
                    "error": format!("Git 拉取更新失败：{e}"),
                });
            }
        }
    } else {
        let tmp_dir = env::temp_dir().join(format!(
            "cm_upd_{}_{}",
            std::process::id(),
            (now_unix_f64() * 1000.0) as u64
        ));
        let _ = fs::create_dir_all(&tmp_dir);
        let zip_url = format!("{repo_url}/archive/refs/heads/{DEFAULT_BRANCH}.zip");
        let zip_path = tmp_dir.join("plugin.zip");
        let res = download_file(&zip_url, &zip_path, timeout_sec)
            .and_then(|_| safe_extract_zip(&zip_path, &tmp_dir.join("src")))
            .and_then(|extracted| sync_managed_tree(&extracted, root).map_err(|e| e.to_string()));
        let _ = fs::remove_dir_all(&tmp_dir);
        if let Err(exc) = res {
            let err_msg = format!("写入更新失败：{exc}");
            log_msg(data_dir, &err_msg);
            return json!({
                "ok": false,
                "needs_manual": true,
                "current_version": prev_ver,
                "repo_url": repo_url,
                "commands": cmds,
                "error": err_msg,
            });
        }
    }

    let new_manifest = read_local_manifest(root);
    let new_ver = new_manifest
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or(&prev_ver)
        .trim()
        .to_string();
    let notes = ["docs/CHANGELOG.md", "CHANGELOG.md"]
        .into_iter()
        .find_map(|rel| {
            fs::read_to_string(root.join(rel))
                .ok()
                .map(|ch| extract_changelog_section(&ch, &new_ver))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();

    let now_ms = (now_unix_f64() * 1000.0) as i64;
    let cur_pid = std::process::id() as i64;
    let auto_reloaded = if auto_refresh {
        refresh_fn(MCP_SERVER_NAME, Some(data_dir))
    } else {
        false
    };

    write_cache(
        data_dir,
        &json!({
            "ok": true,
            "current_version": new_ver,
            "latest_version": new_ver,
            "has_update": false,
            "restart_required": true,
            "pending_restart_version": new_ver,
            "applied_by_pid": cur_pid,
            "checked_at_ms": now_ms,
            "repo_url": repo_url,
            "release_url": format!("{repo_url}/releases"),
            "release_notes": notes,
            "changelog_v": 2,
            "install_mode": if is_git { "git" } else { "zip" },
            "commands": cmds,
            "error": "",
        }),
    );

    let msg = if auto_reloaded {
        format!("已更新至 v{new_ver}（本地配置与状态已保留），已自动触发后台 MCP 服务重载；请关闭并重开本面板使用新版。")
    } else {
        format!("已更新至 v{new_ver}（本地配置与状态已保留），请在 Customizations 中重载插件或重启客户端生效。")
    };

    json!({
        "ok": true,
        "previous_version": prev_ver,
        "updated_version": new_ver,
        "current_version": new_ver,
        "latest_version": new_ver,
        "has_update": false,
        "restart_required": true,
        "pending_restart_version": new_ver,
        "auto_reloaded": auto_reloaded,
        "repo_url": repo_url,
        "release_url": format!("{repo_url}/releases"),
        "release_notes": notes,
        "commands": cmds,
        "message": msg,
        "error": "",
    })
}

pub fn apply_plugin_update(data_dir: &Path) -> Value {
    let root = plugin_root();
    apply_plugin_update_with(
        data_dir,
        25.0,
        &root,
        default_download_file,
        true,
        |srv, dd| schedule_mcp_server_refresh(srv, dd, 0.6),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn test_check_update_and_cache() {
        let tmp = env::temp_dir().join(format!("cm_upd_test1_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let data_dir = tmp.join("data");
        let plugin_dir = tmp.join("plugin");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(plugin_dir.join("ui")).unwrap();
        fs::write(
            plugin_dir.join("plugin.json"),
            json!({
                "name": "conversation-monitor",
                "version": "2.1.0",
                "repository": "https://github.com/LEFTX1/antigravity-conversation-monitor"
            })
            .to_string(),
        )
        .unwrap();

        let mut hits = Vec::new();
        let r1 = check_plugin_update_with(&data_dir, false, 5.0, &plugin_dir, None, |url, _| {
            hits.push(url.to_string());
            if url.contains("plugin.json") {
                Ok(json!({"name": "conversation-monitor", "version": "2.2.0"}).to_string())
            } else {
                Ok("## [2.2.0]\n- Faster polling\n".to_string())
            }
        });
        assert_eq!(r1["ok"], json!(true));
        assert_eq!(r1["has_update"], json!(true));
        assert_eq!(r1["latest_version"], json!("2.2.0"));
        assert!(r1["release_notes"].as_str().unwrap().contains("Faster polling"));
        assert_eq!(hits.len(), 2);

        let r2 = check_plugin_update_with(&data_dir, false, 5.0, &plugin_dir, None, |url, _| {
            hits.push(url.to_string());
            Ok(String::new())
        });
        assert_eq!(r2["from_cache"], json!(true));
        assert_eq!(hits.len(), 2);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_apply_zip_update_preserves_data() {
        let tmp = env::temp_dir().join(format!("cm_upd_test2_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let data_dir = tmp.join("data");
        let plugin_dir = tmp.join("plugin");
        let plugin_data = plugin_dir.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&plugin_data).unwrap();
        fs::create_dir_all(plugin_dir.join("ui")).unwrap();
        fs::write(
            plugin_dir.join("plugin.json"),
            json!({
                "name": "conversation-monitor",
                "version": "2.1.0",
                "repository": "https://github.com/LEFTX1/antigravity-conversation-monitor"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(plugin_data.join("state.json"), r#"{"pinned":["abc"]}"#).unwrap();

        let res = apply_plugin_update_with(
            &data_dir,
            5.0,
            &plugin_dir,
            |_url, dest_zip, _| {
                let f = File::create(dest_zip).unwrap();
                let mut zf = zip::ZipWriter::new(f);
                let opts = SimpleFileOptions::default();
                zf.start_file("repo-main/plugin.json", opts).unwrap();
                zf.write_all(br#"{"name":"conversation-monitor","version":"2.2.0"}"#)
                    .unwrap();
                zf.start_file("repo-main/ui/app.html", opts).unwrap();
                zf.write_all(b"<html>updated</html>").unwrap();
                zf.finish().unwrap();
                Ok(())
            },
            true,
            |name, _| name == MCP_SERVER_NAME,
        );
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["auto_reloaded"], json!(true));
        assert_eq!(res["updated_version"], json!("2.2.0"));
        assert_eq!(
            fs::read_to_string(plugin_data.join("state.json")).unwrap(),
            r#"{"pinned":["abc"]}"#
        );

        let after = check_plugin_update_with(&data_dir, false, 5.0, &plugin_dir, None, |_, _| {
            Err("no net".into())
        });
        assert_eq!(after["has_update"], json!(false));
        assert_eq!(after["restart_required"], json!(true));

        let cache_path = data_dir.join(UPDATE_CACHE_FILENAME);
        let mut cached: Value = serde_json::from_str(&fs::read_to_string(&cache_path).unwrap()).unwrap();
        cached["applied_by_pid"] = json!(std::process::id() as i64 + 99999);
        fs::write(&cache_path, cached.to_string()).unwrap();

        let restarted = check_plugin_update_with(&data_dir, false, 5.0, &plugin_dir, None, |_, _| {
            Err("no net".into())
        });
        assert_eq!(restarted["restart_required"], json!(false));

        let stale = check_plugin_update_with(
            &data_dir,
            false,
            5.0,
            &plugin_dir,
            Some("2.1.0"),
            |_, _| Err("no net".into()),
        );
        assert_eq!(stale["restart_required"], json!(true));
        assert_eq!(stale["current_version"], json!("2.1.0"));
        assert_eq!(stale["pending_restart_version"], json!("2.2.0"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_extract_changelog_section() {
        let long_changelog = [
            "## [2.1.1] - 2026-12-01",
            "",
            "### Fixed",
            &format!("- **更新后自动热重载**：{}", "说明".repeat(160)),
            "- **完整末尾条目**：保留 `RefreshMcpServers` 说明。",
        ]
        .join("\n");
        let notes = extract_changelog_section(&long_changelog, "2.1.1");
        assert!(notes.contains("### Fixed"));
        assert!(notes.ends_with("说明。"));
    }
}
