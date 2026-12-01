//! Developer Diagnostics & Crash Reporting for EffectCraft Android.
//! Intercepts panics, captures backtraces, logs breadcrumbs, and persists crash dumps.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;
use serde_json::{json, Value};

static BREADCRUMBS: Mutex<Vec<String>> = Mutex::new(Vec::new());
const MAX_BREADCRUMBS: usize = 50;

pub fn init(data_dir: Option<PathBuf>) {
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::capture();
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "Box<Any> panic payload".into()
        };
        let location = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())).unwrap_or_else(|| "unknown".into());
        let crumbs = BREADCRUMBS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        
        let crash_report = json!({
            "type": "rust_panic",
            "timestamp": SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0),
            "payload": payload,
            "location": location,
            "backtrace": format!("{backtrace:?}"),
            "breadcrumbs": crumbs,
            "version": env!("CARGO_PKG_VERSION"),
        });

        log::error!("🔥 FATAL PANIC: {payload} at {location}\n{backtrace:?}");

        if let Some(dir) = &data_dir {
            let crash_dir = dir.join("crashes");
            let _ = fs::create_dir_all(&crash_dir);
            let ts = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
            let file_path = crash_dir.join(format!("crash_{ts}.json"));
            if let Ok(bytes) = serde_json::to_vec_pretty(&crash_report) {
                let _ = fs::write(file_path, bytes);
            }
        }
    }));
}

pub fn add_breadcrumb(msg: impl AsRef<str>) {
    let mut list = BREADCRUMBS.lock().unwrap_or_else(|e| e.into_inner());
    if list.len() >= MAX_BREADCRUMBS {
        list.remove(0);
    }
    list.push(format!("[{}] {}", SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0), msg.as_ref()));
}

pub fn collect_unsent_crashes(data_dir: &Path) -> Vec<(PathBuf, Value)> {
    let crash_dir = data_dir.join("crashes");
    let mut reports = Vec::new();
    if let Ok(entries) = fs::read_dir(crash_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().map_or(false, |ext| ext == "json") {
                if let Ok(content) = fs::read_to_string(&p) {
                    if let Ok(val) = serde_json::from_str::<Value>(&content) {
                        reports.push((p, val));
                    }
                }
            }
        }
    }
    reports
}
