mod classifier;
mod config;
mod engine;
mod mcp_stdio;
mod proxy;
mod rpc;
mod translator;
mod updater;

use crate::config::get_data_dir;
use crate::engine::{
    get_snapshot, process_hook_event, restore_all_managed, run_hook, sync_all,
    translate_all_titles,
};
use crate::mcp_stdio::run_mcp_stdio;
use serde_json::{json, Value};
use std::env;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

fn run_delayed_refresh(args: &[String]) {
    let delay_sec: f64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0.6);
    let addr = args.get(2).map(|s| s.as_str()).unwrap_or("");
    let csrf = args.get(3).map(|s| s.as_str()).unwrap_or("");
    let server_name = args.get(4).map(|s| s.as_str()).unwrap_or("");
    if addr.is_empty() || csrf.is_empty() || server_name.is_empty() {
        return;
    }
    thread::sleep(Duration::from_secs_f64(delay_sec.max(0.1)));
    let url = format!("http://{addr}/exa.language_server_pb.LanguageServerService/RefreshMcpServers");
    let body = json!({ "serverName": server_name }).to_string();
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .build();
    let _ = agent
        .post(&url)
        .set("Content-Type", "application/json")
        .set("x-codeium-csrf-token", csrf)
        .send_string(&body);
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();

    if let Some(pos) = args.iter().position(|a| a == "--delayed-refresh") {
        run_delayed_refresh(&args[pos..]);
        return;
    }
    if args.iter().any(|a| a == "--hook") {
        run_hook();
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--bg-event") {
        let raw = args.get(pos + 1).map(|s| s.as_str()).unwrap_or("{}");
        let ev: Value = serde_json::from_str(raw).unwrap_or_else(|_| json!({}));
        let dd = ev
            .get("data_dir")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let resolved_dd = get_data_dir(dd.as_deref());
        let event_name = ev.get("event").and_then(|v| v.as_str()).unwrap_or("");
        let cid = ev
            .get("cid")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let term = ev
            .get("termination_reason")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let err = ev.get("error").and_then(|v| v.as_str()).unwrap_or("");
        process_hook_event(
            Some(&resolved_dd),
            event_name,
            cid,
            term,
            err,
            ev.get("fully_idle"),
        );
        return;
    }
    if args.iter().any(|a| a == "--restore") {
        let res = restore_all_managed(None);
        println!("{}", serde_json::to_string_pretty(&res).unwrap());
        return;
    }
    if args.iter().any(|a| a == "--snapshot") {
        let res = get_snapshot(None);
        println!("{}", serde_json::to_string_pretty(&res).unwrap());
        return;
    }
    if args.iter().any(|a| a == "--translate") {
        let res = translate_all_titles(None, 4);
        println!("{}", serde_json::to_string_pretty(&res).unwrap());
        return;
    }

    let mut data_dir: Option<PathBuf> = None;
    let mut is_mcp = false;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--mcp" {
            is_mcp = true;
        } else if args[i] == "--data_dir" {
            is_mcp = true;
            if i + 1 < args.len() {
                data_dir = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
        } else if let Some(val) = args[i].strip_prefix("--data_dir=") {
            is_mcp = true;
            if !val.is_empty() {
                data_dir = Some(PathBuf::from(val));
            }
        }
        i += 1;
    }

    if is_mcp {
        run_mcp_stdio(data_dir.as_deref());
        return;
    }

    let res = sync_all(None, None, None, false, None, true);
    println!("{}", serde_json::to_string_pretty(&res).unwrap());
}
