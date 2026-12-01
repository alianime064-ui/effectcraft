//! GitHub relay: lets the agent reach the in-app control server (127.0.0.1:9877)
//! without any inbound network path to the phone.
//!
//! Mailbox = comments on one pinned issue in a small private repo. The agent posts
//! `{"cmd": {<control request>}, "upload": ["<path>", ...], "download": ["name", ...], "project": "<folder>"}`;
//! this loop downloads requested assets/fonts, forwards `cmd` to the control server,
//! uploads any requested files as release assets, and posts JSON replies.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use crate::diagnostics;

const REPO: &str = match option_env!("EC_RELAY_REPO") {
    Some(r) => r,
    None => "alianime064-ui/jadecraft-relay",
};
const ISSUE: u64 = 1;
const ARTIFACTS_TAG: &str = "artifacts";
const POLL: Duration = Duration::from_secs(5);
const MAX_TIMEOUT: Duration = Duration::from_secs(600);

pub fn spawn(data_dir: Option<PathBuf>) {
    let Some(token) = option_env!("EC_RELAY_TOKEN") else {
        log::info!("relay: EC_RELAY_TOKEN not set at build time; relay disabled");
        return;
    };
    if token.is_empty() {
        log::info!("relay: EC_RELAY_TOKEN empty; relay disabled");
        return;
    }
    diagnostics::add_breadcrumb("Relay background thread spawned");
    log::info!("relay: starting polling loop for repo {REPO} issue #{ISSUE}");
    std::thread::Builder::new()
        .name("ec-relay".into())
        .spawn(move || {
            let mut last_seen = load_relay_state(data_dir.as_deref()).unwrap_or_else(|| {
                match latest_comment_id(token) {
                    Some(id) => {
                        log::info!("relay: initialized last_seen={id}");
                        id
                    }
                    None => {
                        log::warn!("relay: could not read initial comments; starting from 0");
                        0
                    }
                }
            });
            loop {
                if let Err(e) = poll_once(token, data_dir.as_deref(), &mut last_seen) {
                    diagnostics::add_breadcrumb(format!("relay poll error: {e}"));
                    log::warn!("relay: poll error: {e}");
                }
                std::thread::sleep(POLL);
            }
        })
        .expect("spawn relay thread");
}

fn load_relay_state(data_dir: Option<&Path>) -> Option<u64> {
    let dir = data_dir?;
    let path = dir.join("relay_state");
    let content = std::fs::read_to_string(path).ok()?;
    content.trim().parse::<u64>().ok()
}

fn save_relay_state(data_dir: Option<&Path>, id: u64) {
    if let Some(dir) = data_dir {
        let path = dir.join("relay_state");
        let _ = std::fs::write(path, id.to_string());
    }
}

fn poll_once(token: &str, data_dir: Option<&Path>, last_seen: &mut u64) -> Result<(), String> {
    // Flush any pending crash reports
    if let Some(dir) = data_dir {
        for (path, crash_report) in diagnostics::collect_unsent_crashes(dir) {
            let body_str = serde_json::to_string(&json!({
                "diagnostic_report": crash_report
            })).unwrap_or_else(|_| "{}".into());
            let _ = post_comment(token, &body_str);
            let _ = std::fs::remove_file(path);
        }
    }

    let comments = fetch_latest_comments(token)?;
    for c in comments {
        let Some(id) = c["id"].as_u64() else { continue };
        if *last_seen > 0 && id <= *last_seen {
            continue;
        }
        *last_seen = id;
        save_relay_state(data_dir, id);

        let body = c["body"].as_str().unwrap_or("");
        let Ok(msg) = serde_json::from_str::<Value>(body) else { continue };
        if msg.get("cmd").is_some() || msg.get("download").is_some() {
            diagnostics::add_breadcrumb(format!("Received command ID {id}"));
            let cmd = msg.get("cmd").cloned().unwrap_or(serde_json::Value::Null);
            handle_command(
                token,
                data_dir,
                cmd,
                msg.get("upload").cloned(),
                msg.get("download").cloned(),
                msg.get("project").and_then(Value::as_str),
            );
        }
    }
    Ok(())
}

fn fetch_latest_comments(token: &str) -> Result<Vec<Value>, String> {
    let issue_meta = gh(token, "GET", &format!("/repos/{REPO}/issues/{ISSUE}"), None)?;
    let count = issue_meta["comments"].as_u64().unwrap_or(0);
    let last_page = if count == 0 { 1 } else { ((count - 1) / 100) + 1 };

    let mut result = Vec::new();
    if last_page > 1 {
        let prev_path = format!("/repos/{REPO}/issues/{ISSUE}/comments?page={}&per_page=100", last_page - 1);
        if let Ok(v) = gh(token, "GET", &prev_path, None) {
            if let Some(arr) = v.as_array() {
                result.extend(arr.clone());
            }
        }
    }

    let path = format!("/repos/{REPO}/issues/{ISSUE}/comments?page={last_page}&per_page=100");
    let v = gh(token, "GET", &path, None)?;
    if let Some(arr) = v.as_array() {
        result.extend(arr.clone());
    }

    Ok(result)
}

fn handle_command(
    token: &str,
    data_dir: Option<&Path>,
    mut cmd: Value,
    upload: Option<Value>,
    download: Option<Value>,
    project: Option<&str>,
) {
    let id = cmd.get("id").cloned().unwrap_or(Value::Null);
    
    // Inbound media & font downloader: downloads assets to internal app storage
    let mut downloaded = Vec::new();
    if let (Some(dir), Some(list)) = (data_dir, download.and_then(|d| d.as_array().cloned())) {
        let sanitized_proj = project
            .map(|p| p.chars().filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-').collect::<String>())
            .filter(|s| !s.is_empty());
        
        let target_media_dir = match &sanitized_proj {
            Some(proj) => dir.join("media").join(proj),
            None => dir.join("media"),
        };
        let fonts_dir = dir.join("fonts");
        let _ = std::fs::create_dir_all(&target_media_dir);
        let _ = std::fs::create_dir_all(&fonts_dir);

        for item in list {
            let (target_url, name) = if let Some(s) = item.as_str() {
                if !s.starts_with("http://") && !s.starts_with("https://") {
                    match resolve_release_asset(token, s) {
                        Ok(u) => (u, s.to_string()),
                        Err(e) => {
                            downloaded.push(json!({"name": s, "error": format!("resolve error: {e}")}));
                            continue;
                        }
                    }
                } else {
                    (s.to_string(), file_name(s))
                }
            } else if let Some(obj) = item.as_object() {
                let u = obj.get("url").and_then(Value::as_str).unwrap_or("").to_string();
                let n = obj.get("name").and_then(Value::as_str).map(String::from).unwrap_or_else(|| file_name(&u));
                (u, n)
            } else {
                continue;
            };
            if target_url.is_empty() { continue; }

            let is_font = name.ends_with(".ttf") || name.ends_with(".otf") || name.ends_with(".ttc") || name.ends_with(".otc");
            let dest = if is_font { fonts_dir.join(&name) } else { target_media_dir.join(&name) };

            diagnostics::add_breadcrumb(format!("Downloading asset {name} -> {}", dest.display()));
            match download_file_with_retry(token, &target_url, &dest, 3) {
                Ok(bytes) => {
                    diagnostics::add_breadcrumb(format!("Downloaded {name} ({bytes} bytes)"));
                    if is_font {
                        if let Ok(font_bytes) = std::fs::read(&dest) {
                            let faces = effectcraft_text::fonts::add_font_data(font_bytes);
                            diagnostics::add_breadcrumb(format!("Hot-registered font {name} ({} faces)", faces.len()));
                        }
                    }
                    downloaded.push(json!({"name": name, "path": dest.to_string_lossy(), "bytes": bytes}));
                }
                Err(e) => {
                    diagnostics::add_breadcrumb(format!("Download failed for {name}: {e}"));
                    downloaded.push(json!({"name": name, "url": target_url, "error": e}));
                }
            }
        }
    }

    // Screenshot ergonomics: `render.frame` with a relative path is redirected into the
    // app's data dir and the file is auto-uploaded after a successful render.
    let mut render_path: Option<PathBuf> = None;
    if cmd.get("method").and_then(Value::as_str) == Some("render.frame") {
        if let Some(dir) = data_dir {
            let dir = dir.join("relay_shots");
            let _ = std::fs::create_dir_all(&dir);
            let name = cmd
                .pointer("/params/path")
                .and_then(Value::as_str)
                .map(file_name)
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| format!("frame-{}.png", unix_ms()));
            let p = dir.join(name);
            if let Some(params) = cmd.get_mut("params").and_then(Value::as_object_mut) {
                params.insert("path".into(), json!(p.to_string_lossy()));
                params.insert("write".into(), json!(true));
                params.remove("base64");
                render_path = Some(p);
            }
        }
    }

    let response = if cmd.is_null() {
        json!({"ok": true, "result": "download_only"})
    } else if cmd.get("relay").is_some() {
        json!({"ok": true, "result": {"pong": true, "version": env!("CARGO_PKG_VERSION")}})
    } else {
        diagnostics::add_breadcrumb(format!("Forwarding RPC method {:?} to 127.0.0.1:9877", cmd.get("method")));
        forward_to_control(&cmd)
    };

    let mut uploads = Vec::new();
    if let Some(p) = render_path.filter(|_| response.get("ok").and_then(Value::as_bool).unwrap_or(false)) {
        match upload_artifact(token, &p) {
            Ok(url) => uploads.push(json!({"name": file_name(&p.to_string_lossy()), "url": url})),
            Err(e) => uploads.push(json!({"name": file_name(&p.to_string_lossy()), "error": e})),
        }
    }
    if let Some(list) = upload.and_then(|u| u.as_array().cloned()) {
        for p in list.iter().filter_map(Value::as_str) {
            match upload_artifact(token, Path::new(p)) {
                Ok(url) => uploads.push(json!({"name": file_name(p), "url": url})),
                Err(e) => uploads.push(json!({"name": file_name(p), "error": e})),
            }
        }
    }

    let mut reply = json!({"reply": {"id": id, "response": scrub_big(response)}});
    if !uploads.is_empty() {
        reply["reply"]["uploads"] = json!(uploads);
    }
    if !downloaded.is_empty() {
        reply["reply"]["downloads"] = json!(downloaded);
    }

    let body_str = serde_json::to_string(&reply).unwrap_or_else(|_| "{}".into());
    if let Err(e) = post_comment(token, &body_str) {
        diagnostics::add_breadcrumb(format!("Post reply failed: {e}"));
        log::warn!("relay: could not post reply: {e}");
    } else {
        diagnostics::add_breadcrumb("Reply posted successfully to GitHub");
    }
}

fn post_comment(token: &str, body_text: &str) -> Result<Value, String> {
    let path = format!("/repos/{REPO}/issues/{ISSUE}/comments");
    let payload = json!({"body": body_text});
    gh(token, "POST", &path, Some(payload))
}

fn scrub_big(mut v: Value) -> Value {
    if let Some(obj) = v.get_mut("result").and_then(Value::as_object_mut) {
        if let Some(Value::String(b64)) = obj.get("png_base64") {
            let len = b64.len();
            if len > 500 {
                obj.remove("png_base64");
                obj.insert("png_dropped".into(), json!(format!("{len} chars; re-request with `write: true` to save to disk")));
            }
        }
    }
    v
}

fn forward_to_control(cmd: &Value) -> Value {
    let mut stream = match TcpStream::connect(("127.0.0.1", 9877)) {
        Ok(s) => s,
        Err(e) => return json!({"ok": false, "error": format!("cannot reach control server: {e}")}),
    };
    let _ = stream.set_read_timeout(Some(MAX_TIMEOUT));
    let mut line = match serde_json::to_string(cmd) {
        Ok(s) => s,
        Err(e) => return json!({"ok": false, "error": format!("serialize error: {e}")}),
    };
    line.push('\n');
    if let Err(e) = stream.write_all(line.as_bytes()) {
        return json!({"ok": false, "error": format!("write error: {e}")});
    }
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    match reader.read_line(&mut resp_line) {
        Ok(0) => json!({"ok": false, "error": "control server closed connection"}),
        Ok(_) => serde_json::from_str(&resp_line).unwrap_or_else(|e| {
            json!({"ok": false, "error": format!("bad json from control: {e}; raw: {resp_line}")})
        }),
        Err(e) => json!({"ok": false, "error": format!("read error: {e}")}),
    }
}

fn upload_artifact(token: &str, path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let rel_id = ensure_artifacts_release(token)?;
    let name = format!("{}-{}", unix_ms(), file_name(path.to_str().unwrap_or("f")));
    let url = format!("https://uploads.github.com/repos/{REPO}/releases/{rel_id}/assets?name={name}");

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(MAX_TIMEOUT))
        .build()
        .into();
    let mut resp = agent
        .post(&url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .header("Content-Type", "application/octet-stream")
        .header("User-Agent", "effectcraft-android")
        .send(&bytes[..])
        .map_err(|e| e.to_string())?;

    let v: Value = resp.body_mut().read_json().map_err(|e| e.to_string())?;
    v["browser_download_url"].as_str().map(str::to_string).ok_or_else(|| "no download url".into())
}

fn ensure_artifacts_release(token: &str) -> Result<u64, String> {
    let path = format!("/repos/{REPO}/releases/tags/{ARTIFACTS_TAG}");
    if let Ok(v) = gh(token, "GET", &path, None) {
        if let Some(id) = v["id"].as_u64() {
            return Ok(id);
        }
    }
    let create_path = format!("/repos/{REPO}/releases");
    let body = json!({
        "tag_name": ARTIFACTS_TAG,
        "name": "Relay artifacts",
        "body": "Files rendered or uploaded by EffectCraft Android relay."
    });
    let v = gh(token, "POST", &create_path, Some(body))?;
    v["id"].as_u64().ok_or_else(|| "create release did not return id".into())
}

fn resolve_release_asset(token: &str, name: &str) -> Result<String, String> {
    let path = format!("/repos/{REPO}/releases/tags/{ARTIFACTS_TAG}");
    let rel = gh(token, "GET", &path, None)?;
    let assets = rel.get("assets").and_then(Value::as_array).ok_or_else(|| "no assets in release".to_string())?;
    for a in assets {
        if a.get("name").and_then(Value::as_str) == Some(name) {
            if let Some(u) = a.get("url").and_then(Value::as_str) {
                return Ok(u.to_string());
            }
        }
    }
    Err(format!("asset `{name}` not found in artifacts release"))
}

fn download_file_with_retry(token: &str, url: &str, dest: &Path, retries: u32) -> Result<u64, String> {
    let mut last_err = String::new();
    for attempt in 0..retries {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1 + attempt as u64));
        }
        match download_file(token, url, dest) {
            Ok(bytes) => return Ok(bytes),
            Err(e) => last_err = e,
        }
    }
    Err(format!("failed after {retries} attempts: {last_err}"))
}

fn download_file(token: &str, url: &str, dest: &Path) -> Result<u64, String> {
    if let Some(parent) = dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let part_path = dest.with_extension(format!("part.{}", unix_ms()));
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(MAX_TIMEOUT))
        .build()
        .into();
    let mut req = agent.get(url).header("User-Agent", "effectcraft-android");
    if url.contains("github.com") || url.contains("githubusercontent.com") {
        req = req.header("Authorization", &format!("Bearer {token}"))
                 .header("Accept", "application/octet-stream");
    }
    let resp = req.call().map_err(|e| format!("http get error: {e}"))?;
    let mut reader = resp.into_body().into_reader();
    let mut file = std::fs::File::create(&part_path).map_err(|e| format!("file create error: {e}"))?;
    let bytes = std::io::copy(&mut reader, &mut file).map_err(|e| format!("copy error: {e}"))?;
    drop(file);

    std::fs::rename(&part_path, dest).map_err(|e| format!("rename error: {e}"))?;
    Ok(bytes)
}

fn latest_comment_id(token: &str) -> Option<u64> {
    let comments = fetch_latest_comments(token).ok()?;
    comments.iter().filter_map(|c| c["id"].as_u64()).max()
}

fn gh(token: &str, method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(45)))
        .build()
        .into();
    let url = format!("https://api.github.com{path}");
    let auth = format!("Bearer {token}");
    let resp = match (method, body) {
        ("GET", _) => agent
            .get(&url)
            .header("Authorization", &auth)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "effectcraft-android")
            .call(),
        ("PATCH", Some(b)) => agent
            .patch(&url)
            .header("Authorization", &auth)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "effectcraft-android")
            .send_json(&b),
        ("POST", Some(b)) => agent
            .post(&url)
            .header("Authorization", &auth)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "effectcraft-android")
            .send_json(&b),
        ("POST", None) => agent
            .post(&url)
            .header("Authorization", &auth)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "effectcraft-android")
            .send_empty(),
        (_, Some(b)) => agent
            .post(&url)
            .header("Authorization", &auth)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "effectcraft-android")
            .send_json(&b),
        (_, None) => agent
            .get(&url)
            .header("Authorization", &auth)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "effectcraft-android")
            .call(),
    };
    match resp {
        Ok(mut r) => r.body_mut().read_json().map_err(|e| e.to_string()),
        Err(ureq::Error::StatusCode(code)) => Err(format!("github {code} on {method} {path}")),
        Err(e) => Err(e.to_string()),
    }
}

fn file_name(p: &str) -> String {
    Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into())
}

fn unix_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}
