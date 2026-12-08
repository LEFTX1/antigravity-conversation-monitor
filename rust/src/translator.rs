use crate::classifier::strip_status_badges;
use crate::config::{home_dir, log_msg};
use crate::proxy::build_external_agent;
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use url::Url;

pub const TRANSLATION_CACHE_FILENAME: &str = "translations_cache.json";
const FAILED_BACKOFF_SEC: f64 = 120.0;

fn failed_backoff() -> &'static Mutex<HashMap<String, Instant>> {
    static MAP: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn term_rules() -> &'static [(Regex, &'static str)] {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        vec![
            (Regex::new(r"反重力").unwrap(), "Antigravity"),
            (Regex::new(r"驱动器\s*([A-Za-z])").unwrap(), "${1} 盘"),
            (Regex::new(r"([A-Za-z])\s*盘").unwrap(), "${1} 盘"),
            (Regex::new(r"吃到饱").unwrap(), "自助"),
            (Regex::new(r"音讯").unwrap(), "音频"),
            (Regex::new(r"视讯").unwrap(), "视频"),
            (Regex::new(r"文稿提取提取").unwrap(), "视频文稿提取"),
            (Regex::new(r"项目文件").unwrap(), "工程文件"),
            (Regex::new(r"令牌").unwrap(), "Token"),
        ]
    })
}

fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?i)(?:https?://|file://|ui://)\S+$").unwrap())
}
fn win_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z]:[\\/].*$").unwrap())
}
fn unix_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/(?:[^/\s]+/)*[^/\s]+$").unwrap())
}
fn uuid_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
    })
}
fn ascii_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z]{2,}").unwrap())
}
fn caps_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([A-Z][A-Z0-9_-]{1,15})\s*[:：]\s*(.+)$").unwrap())
}
fn translated_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[^:：\n]{1,24}\s*[:：]\s*(.+)$").unwrap())
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn has_cjk(text: &str) -> bool {
    text.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
}

pub fn needs_translation(clean_title: &str) -> bool {
    let stripped = strip_status_badges(clean_title, None);
    let s = stripped.trim();
    if s.is_empty() || has_cjk(s) {
        return false;
    }
    if url_re().is_match(s)
        || win_path_re().is_match(s)
        || unix_path_re().is_match(s)
        || uuid_re().is_match(s)
    {
        return false;
    }
    ascii_word_re().is_match(s)
}

pub fn post_process_translation(text: &str, original: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let trimmed = text.trim().trim_matches(|c| c == '"' || c == '\'');
    let mut res = strip_status_badges(&collapse_ws(trimmed), None);
    for (pat, repl) in term_rules() {
        res = pat.replace_all(&res, *repl).into_owned();
    }
    res = collapse_ws(&res);

    let orig_clean = strip_status_badges(original, None);
    if let Some(caps) = caps_prefix_re().captures(orig_clean.trim()) {
        if !res.is_empty() {
            let prefix = &caps[1];
            if !res.to_ascii_uppercase().starts_with(prefix) {
                if let Some(tr) = translated_prefix_re().captures(&res) {
                    res = format!("{prefix}：{}", tr[1].trim());
                }
            }
        }
    }
    res
}

fn read_json_dict(path: &Path) -> BTreeMap<String, String> {
    let Ok(raw_bytes) = fs::read(path) else {
        return BTreeMap::new();
    };
    let text = String::from_utf8_lossy(&raw_bytes);
    let trimmed = text.trim_start_matches('\u{feff}');
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        if let Some(vs) = v.as_str() {
            out.insert(k, vs.to_string());
        }
    }
    out
}

pub fn save_translation_cache(data_dir: &Path, cache: &BTreeMap<String, String>) {
    let _ = fs::create_dir_all(data_dir);
    let path = data_dir.join(TRANSLATION_CACHE_FILENAME);
    let tmp = data_dir.join(format!(
        "{TRANSLATION_CACHE_FILENAME}.{}.tmp",
        std::process::id()
    ));
    if let Ok(text) = serde_json::to_string_pretty(cache) {
        if fs::write(&tmp, text.as_bytes()).is_ok() {
            let _ = fs::rename(&tmp, &path);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
}

fn migrate_legacy_cache(legacy_path: &Path) -> BTreeMap<String, String> {
    let raw = read_json_dict(legacy_path);
    let mut migrated = BTreeMap::new();
    for (raw_key, raw_val) in raw {
        let clean_key = collapse_ws(&strip_status_badges(&raw_key, None));
        if clean_key.is_empty() || has_cjk(&clean_key) || !needs_translation(&clean_key) {
            continue;
        }
        let clean_val = post_process_translation(&raw_val, &clean_key);
        if clean_val.is_empty() || clean_val == clean_key {
            continue;
        }
        migrated.insert(clean_key, clean_val);
    }
    migrated
}

fn default_legacy_cache_path() -> Option<PathBuf> {
    home_dir().map(|h| {
        h.join(".gemini")
            .join("config")
            .join("plugins")
            .join("auto-translate-conversations")
            .join(TRANSLATION_CACHE_FILENAME)
    })
}

pub fn load_translation_cache(
    data_dir: &Path,
    legacy_path: Option<&Path>,
) -> BTreeMap<String, String> {
    let path = data_dir.join(TRANSLATION_CACHE_FILENAME);
    if path.is_file() {
        return read_json_dict(&path);
    }
    let migrated = if let Some(lp) = legacy_path {
        migrate_legacy_cache(lp)
    } else if let Some(def_lp) = default_legacy_cache_path() {
        migrate_legacy_cache(&def_lp)
    } else {
        BTreeMap::new()
    };
    if !migrated.is_empty() {
        save_translation_cache(data_dir, &migrated);
        log_msg(
            data_dir,
            &format!("Migrated {} cached translations from legacy plugin", migrated.len()),
        );
    }
    migrated
}

fn default_google_translate_single(text: &str, timeout: Duration) -> Result<String, String> {
    let url = Url::parse_with_params(
        "https://translate.googleapis.com/translate_a/single",
        &[
            ("client", "gtx"),
            ("sl", "auto"),
            ("tl", "zh-CN"),
            ("dt", "t"),
            ("q", text),
        ],
    )
    .map_err(|e| e.to_string())?;
    let agent = build_external_agent(timeout);
    let resp = agent
        .get(url.as_str())
        .set("User-Agent", "Mozilla/5.0")
        .call()
        .map_err(|e| e.to_string())?;
    let raw = resp.into_string().map_err(|e| e.to_string())?;
    let data: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    let mut joined = String::new();
    if let Some(arr) = data.get(0).and_then(|v| v.as_array()) {
        for part in arr {
            if let Some(chunk) = part.get(0).and_then(|v| v.as_str()) {
                joined.push_str(chunk);
            }
        }
    }
    Ok(joined.trim().to_string())
}

fn default_google_translate(lines: &[String], timeout: Duration) -> Result<Vec<String>, String> {
    if lines.is_empty() {
        return Ok(Vec::new());
    }
    let combined = lines.join("\n");
    let translated_text = default_google_translate_single(&combined, timeout)?;
    let split_lines: Vec<String> = translated_text
        .split('\n')
        .map(|s| s.trim().to_string())
        .collect();
    if split_lines.len() == lines.len() {
        return Ok(split_lines);
    }
    if lines.len() == 1 {
        return Ok(vec![translated_text.trim().to_string()]);
    }
    let mut out = Vec::with_capacity(lines.len());
    for item in lines {
        out.push(default_google_translate_single(item, timeout)?);
    }
    Ok(out)
}

pub fn translate_clean_titles_with<F>(
    titles: &[String],
    data_dir: &Path,
    allow_network: bool,
    timeout_sec: f64,
    max_batch: usize,
    mut caller: F,
) -> HashMap<String, String>
where
    F: FnMut(&[String], Duration) -> Result<Vec<String>, String>,
{
    let mut unique_targets = Vec::new();
    let mut seen = HashSet::new();
    for raw in titles {
        let clean = collapse_ws(&strip_status_badges(raw, None));
        if !clean.is_empty() && needs_translation(&clean) && seen.insert(clean.clone()) {
            unique_targets.push(clean);
        }
    }
    if unique_targets.is_empty() {
        return HashMap::new();
    }

    let mut cache = load_translation_cache(data_dir, None);
    let mut results = HashMap::new();
    let now = Instant::now();
    let mut to_query = Vec::new();

    for orig in &unique_targets {
        if let Some(cached) = cache.get(orig) {
            let processed = post_process_translation(cached, orig);
            if !processed.is_empty() && processed != *orig {
                results.insert(orig.clone(), processed);
            }
            continue;
        }
        if !allow_network {
            continue;
        }
        let blocked = failed_backoff()
            .lock()
            .ok()
            .and_then(|m| m.get(orig).copied())
            .map(|until| until > now)
            .unwrap_or(false);
        if !blocked {
            to_query.push(orig.clone());
        }
    }

    if to_query.is_empty() || !allow_network {
        return results;
    }

    let batch_len = max_batch.max(1).min(to_query.len());
    let batch = &to_query[..batch_len];
    let timeout = Duration::from_secs_f64(timeout_sec.max(0.5));

    match caller(batch, timeout) {
        Ok(mut translated_lines) => {
            if translated_lines.len() != batch.len() {
                if batch.len() > 1 {
                    let mut resolved = Vec::with_capacity(batch.len());
                    for item in batch {
                        let single = [item.clone()];
                        match caller(&single, timeout) {
                            Ok(sub) if !sub.is_empty() => resolved.push(sub[0].clone()),
                            Ok(_) => resolved.push(item.clone()),
                            Err(e) => {
                                let retry_at =
                                    Instant::now() + Duration::from_secs_f64(FAILED_BACKOFF_SEC);
                                if let Ok(mut guard) = failed_backoff().lock() {
                                    for b in batch {
                                        guard.insert(b.clone(), retry_at);
                                    }
                                }
                                log_msg(data_dir, &format!("Auto-translate network error: {e}"));
                                return results;
                            }
                        }
                    }
                    translated_lines = resolved;
                } else {
                    translated_lines = vec![translated_lines
                        .first()
                        .cloned()
                        .unwrap_or_else(|| batch[0].clone())];
                }
            }

            let mut cache_dirty = false;
            for (orig, raw_zh) in batch.iter().zip(translated_lines.iter()) {
                let processed = post_process_translation(raw_zh, orig);
                if !processed.is_empty() && processed != *orig && has_cjk(&processed) {
                    cache.insert(orig.clone(), processed.clone());
                    results.insert(orig.clone(), processed);
                    if let Ok(mut guard) = failed_backoff().lock() {
                        guard.remove(orig);
                    }
                    cache_dirty = true;
                } else if let Ok(mut guard) = failed_backoff().lock() {
                    guard.insert(
                        orig.clone(),
                        Instant::now() + Duration::from_secs_f64(FAILED_BACKOFF_SEC),
                    );
                }
            }
            if cache_dirty {
                save_translation_cache(data_dir, &cache);
            }
        }
        Err(exc) => {
            let retry_at = Instant::now() + Duration::from_secs_f64(FAILED_BACKOFF_SEC);
            if let Ok(mut guard) = failed_backoff().lock() {
                for orig in batch {
                    guard.insert(orig.clone(), retry_at);
                }
            }
            log_msg(data_dir, &format!("Auto-translate network error: {exc}"));
        }
    }

    results
}

pub fn translate_clean_titles(
    titles: &[String],
    data_dir: &Path,
    allow_network: bool,
    timeout_sec: f64,
    max_batch: usize,
) -> HashMap<String, String> {
    translate_clean_titles_with(
        titles,
        data_dir,
        allow_network,
        timeout_sec,
        max_batch,
        default_google_translate,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn test_has_cjk_and_needs_translation() {
        assert!(has_cjk("修复登录 Bug"));
        assert!(!has_cjk("Fix Login Bug"));

        assert!(needs_translation("Fix Login Bug"));
        assert!(needs_translation("🟢 Fix Login Bug"));
        assert!(!needs_translation("修复登录 Bug"));
        assert!(!needs_translation(""));
        assert!(!needs_translation("https://github.com/LEFTX1/repo"));
        assert!(!needs_translation(r"C:\Users\Administrator\project"));
        assert!(!needs_translation("141b3040-729a-45e4-b956-35b44c5fa094"));
        assert!(!needs_translation("12345"));
    }

    #[test]
    fn test_post_process_terminology_and_prefix() {
        assert_eq!(
            post_process_translation(r#"  "反重力 驱动器 E 令牌 优化"  "#, ""),
            "Antigravity E 盘 Token 优化"
        );
        assert_eq!(
            post_process_translation("🟢🔵 代理：GitHub 发布 v2.0.0", "AGENTS: GitHub Release v2.0.0"),
            "AGENTS：GitHub 发布 v2.0.0"
        );
    }

    #[test]
    fn test_cache_hit_offline_mismatch_and_backoff() {
        if let Ok(mut g) = failed_backoff().lock() {
            g.clear();
        }
        let tmp = env::temp_dir().join(format!("cm_tr_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let data_dir = tmp.join("data");
        fs::create_dir_all(&data_dir).unwrap();

        let mut call_count = 0usize;
        let titles = vec![
            "🟢 Fix Login Bug".to_string(),
            "Add Dark Mode".to_string(),
            "修复完成".to_string(),
        ];
        let res1 = translate_clean_titles_with(
            &titles,
            &data_dir,
            true,
            5.0,
            10,
            |lines, _| {
                call_count += 1;
                if lines.len() > 1 {
                    return Ok(vec!["only one line".to_string()]);
                }
                let out = match lines[0].as_str() {
                    "Fix Login Bug" => "修复登录 Bug",
                    "Add Dark Mode" => "添加深色模式",
                    other => other,
                };
                Ok(vec![out.to_string()])
            },
        );
        assert_eq!(res1.get("Fix Login Bug").unwrap(), "修复登录 Bug");
        assert_eq!(res1.get("Add Dark Mode").unwrap(), "添加深色模式");
        assert_eq!(call_count, 3);

        let res2 = translate_clean_titles_with(
            &["Fix Login Bug".to_string(), "Add Dark Mode".to_string()],
            &data_dir,
            false,
            5.0,
            10,
            |_, _| {
                call_count += 1;
                Ok(vec![])
            },
        );
        assert_eq!(res2.get("Fix Login Bug").unwrap(), "修复登录 Bug");
        assert_eq!(res2.get("Add Dark Mode").unwrap(), "添加深色模式");
        assert_eq!(call_count, 3);

        let mut fail_attempts = 0usize;
        let r_fail1 = translate_clean_titles_with(
            &["Transient Failure Title".to_string()],
            &data_dir,
            true,
            5.0,
            10,
            |_, _| {
                fail_attempts += 1;
                Err("network down".to_string())
            },
        );
        let r_fail2 = translate_clean_titles_with(
            &["Transient Failure Title".to_string()],
            &data_dir,
            true,
            5.0,
            10,
            |_, _| {
                fail_attempts += 1;
                Err("network down".to_string())
            },
        );
        assert!(r_fail1.is_empty());
        assert!(r_fail2.is_empty());
        assert_eq!(fail_attempts, 1);

        // Legacy migration test
        let data_dir2 = tmp.join("data2");
        fs::create_dir_all(&data_dir2).unwrap();
        let legacy_path = tmp.join("legacy_cache.json");
        fs::write(
            &legacy_path,
            serde_json::json!({
                "🟢 Fix Connection Error": "🟢 修复连接错误",
                "🟢🔵 AGENTS：GitHub Release v2.0.0": "🟢🔵 代理：GitHub 发布 v2.0.0",
                "🟢 12345": "12345",
                "🟢 添加预览图": "🟢 添加预览图"
            })
            .to_string(),
        )
        .unwrap();
        let migrated = load_translation_cache(&data_dir2, Some(&legacy_path));
        assert_eq!(migrated.get("Fix Connection Error").unwrap(), "修复连接错误");
        assert_eq!(
            migrated.get("AGENTS：GitHub Release v2.0.0").unwrap(),
            "AGENTS：GitHub 发布 v2.0.0"
        );
        assert!(!migrated.contains_key("12345"));
        assert!(!migrated.contains_key("🟢 添加预览图"));
        assert!(data_dir2.join(TRANSLATION_CACHE_FILENAME).is_file());

        let _ = fs::remove_dir_all(&tmp);
    }
}
