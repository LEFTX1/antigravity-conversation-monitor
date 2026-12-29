mod classifier;
mod config;
mod engine;
mod mcp_stdio;
mod proxy;
mod rpc;
mod translator;
mod updater;

use crate::config::{get_data_dir, is_unexpanded_data_dir};
use crate::engine::{
    get_snapshot, process_hook_event, restore_all_managed, run_hook, sync_all,
    translate_all_titles,
};
use crate::mcp_stdio::run_mcp_stdio;
use serde_json::{json, Value};
use std::env;
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();

    let mut data_dir: Option<PathBuf> = None;
    let mut is_mcp = false;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--mcp" {
            is_mcp = true;
        } else if args[i] == "--data_dir" {
            if i + 1 < args.len() {
                if !is_unexpanded_data_dir(&args[i + 1]) {
                    data_dir = Some(PathBuf::from(args[i + 1].trim()));
                }
                i += 1;
            }
        } else if let Some(val) = args[i].strip_prefix("--data_dir=") {
            if !is_unexpanded_data_dir(val) {
                data_dir = Some(PathBuf::from(val.trim()));
            }
        }
        i += 1;
    }

    if args.iter().any(|a| a == "--hook") {
        run_hook(data_dir.as_deref());
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--bg-event") {
        let raw = args.get(pos + 1).map(|s| s.as_str()).unwrap_or("{}");
        let ev: Value = serde_json::from_str(raw).unwrap_or_else(|_| json!({}));
        let dd = ev
            .get("data_dir")
            .and_then(|v| v.as_str())
            .filter(|s| !is_unexpanded_data_dir(s))
            .map(|s| PathBuf::from(s.trim()))
            .or(data_dir);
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
        let res = restore_all_managed(data_dir.as_deref());
        println!("{}", serde_json::to_string_pretty(&res).unwrap());
        return;
    }
    if args.iter().any(|a| a == "--snapshot") {
        let res = get_snapshot(data_dir.as_deref());
        println!("{}", serde_json::to_string_pretty(&res).unwrap());
        return;
    }
    if args.iter().any(|a| a == "--translate") {
        let res = translate_all_titles(data_dir.as_deref(), 4);
        println!("{}", serde_json::to_string_pretty(&res).unwrap());
        return;
    }

    if is_mcp {
        run_mcp_stdio(data_dir.as_deref());
        return;
    }

    let res = sync_all(data_dir.as_deref(), None, None, false, None, true);
    println!("{}", serde_json::to_string_pretty(&res).unwrap());
}
