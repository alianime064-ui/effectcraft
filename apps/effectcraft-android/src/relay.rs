//! GitHub relay: lets the agent reach the in-app control server (127.0.0.1:9877)
//! without any inbound network path to the phone.
//!
//! Mailbox = comments on one pinned issue in a small private repo. The agent posts
//! `{"cmd": {<control request>}, "upload": ["<path>", ...]}`; this loop forwards `cmd`
//! to the control server, uploads any requested files as release assets, and posts
//! `{"reply": {"id": .., "response": .., "uploads": [{"name","url"}]}}`.
//!
//! The token comes from `EC_RELAY_TOKEN` at build time (CI secret); without it the
//! relay stays off and the app is otherwise unchanged.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

const REPO: &str = match option_env!("EC_RELAY_REPO") {
    Some(r) => r,
    None => "alianime064-ui/jadecraft-relay",
};
const ISSUE: u64 = 1;
const ARTIFACTS_TAG: &str = "artifacts";
const POLL: Duration = Duration::from_secs(5);
const MAX_COMMENT: usize = 60_000;
const TOKEN: Option<&str> = option_env!("EC_RELAY_TOKEN");

pub fn spawn(data_dir: Option<PathBuf>) {
    let Some(token) = TOKEN.filter(|t| !t.is_empty()) else {
        log::info!("relay: EC_RELAY_TOKEN not set at build time; agent relay disabled");
        return;
    };
    let token = token.to_string();
    std::thread::spawn(move || run(data_dir, token));
    log::info!("relay: polling {REPO} issue #{ISSUE} every {}s", POLL.as_secs());
}

fn run(data_dir: Option<PathBuf>, token: String) {
    let state_path = data_dir.as_ref().map(|d| d.join("relay_state"));
    // Never replay history: without state, start at the newest comment.
    let mut last_seen: u64 = state_path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(|| latest_comment_id(&token).unwrap_or(0));
    loop {
        match poll_once(&token, data_dir.as_deref(), &mut last_seen) {
            Ok(()) => {
                if let Some(p) = &state_path {
                    let _ = std::fs::write(p, last_seen.to_string());
                }
            }
            Err(e) => log::warn!("relay poll: {e}"),
        }
        std::thread::sleep(POLL);
    }
}

fn poll_once(token: &str, data_dir: Option<&Path>, last_seen: &mut u64) -> Result<(), String> {
    let comments = gh(
        token,
        "GET",
        &format!("/repos/{REPO}/issues/{ISSUE}/comments?per_page=100"),
        None,
    )?;
    let Some(list) = comments.as_array() else { return Ok(()) };
    for c in list {
        let id = c["id"].as_u64().unwrap_or(0);
        if id <= *last_seen {
            continue;
        }
        *last_seen = id;
        let body = c["body"].as_str().unwrap_or("");
        let Ok(msg) = serde_json::from_str::<Value>(body) else { continue };
        if msg.get("cmd").is_some() || msg.get("download").is_some() {
            let cmd = msg.get("cmd").cloned().unwrap_or(serde_json::Value::Null);
            handle_command(token, data_dir, cmd, msg.get("upload").cloned(), msg.get("download").cloned());
        }
    }
    Ok(())
}

fn handle_command(token: &str, data_dir: Option<&Path>, mut cmd: Value, upload: Option<Value>, download: Option<Value>) {
    let mut downloaded = Vec::new();
    if let (Some(dir), Some(list)) = (data_dir, download.and_then(|d| d.as_array().cloned())) {
        let media_dir = dir.join("media");
        for item in list {
            let (url, name) = if let Some(s) = item.as_str() {
                (s, file_name(s))
            } else if let Some(obj) = item.as_object() {
                let u = obj.get("url").and_then(Value::as_str).unwrap_or("");
                let n = obj.get("name").and_then(Value::as_str).map(String::from).unwrap_or_else(|| file_name(u));
                (u, n)
            } else {
                continue;
            };
            if url.is_empty() { continue; }
            let dest = media_dir.join(&name);
            match download_file(token, url, &dest) {
                Ok(bytes) => downloaded.push(json!({"name": name, "path": dest.to_string_lossy(), "bytes": bytes})),
                Err(e) => downloaded.push(json!({"name": name, "url": url, "error": e})),
            }
        }
    }
    let id = cmd.get("id").cloned().unwrap_or(Value::Null);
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
    let response = if cmd.get("relay").is_some() {
        json!({"ok": true, "result": {"pong": true, "version": env!("CARGO_PKG_VERSION")}})
    } else {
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
    let body = reply.to_string();
    let body = if body.len() > MAX_COMMENT { format!("{}…(truncated)", &body[..MAX_COMMENT]) } else { body };
    match gh(token, "POST", &format!("/repos/{REPO}/issues/{ISSUE}/comments"), Some(json!({"body": body}))) {
        Ok(_) => log::info!("relay: replied"),
        Err(e) => log::warn!("relay: reply failed: {e}"),
    }
}

/// Huge inline payloads (base64 frames) don't belong in comments; drop them with a note.
fn scrub_big(mut v: Value) -> Value {
    if let Some(r) = v.get_mut("result").and_then(Value::as_object_mut) {
        if let Some(png) = r.get("png").and_then(Value::as_str) {
            let len = png.len();
            if len > 4000 {
                r.remove("png");
                r.insert("png_dropped".into(), json!(format!("{len} chars; re-request with write+upload")));
            }
        }
    }
    v
}

fn forward_to_control(cmd: &Value) -> Value {
    let line = cmd.to_string() + "\n";
    let run = || -> Result<String, String> {
        let mut s = TcpStream::connect(("127.0.0.1", 9877)).map_err(|e| format!("control server: {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(65))).ok();
        s.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        let mut reply = String::new();
        BufReader::new(s).read_line(&mut reply).map_err(|e| e.to_string())?;
        Ok(reply)
    };
    match run() {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|_| json!({"ok": false, "error": "bad reply", "raw": text})),
        Err(e) => json!({"ok": false, "error": e}),
    }
}

fn upload_artifact(token: &str, path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read {path:?}: {e}"))?;
    let rel = artifacts_release(token)?;
    let rel_id = rel["id"].as_u64().ok_or("release id missing")?;
    let name = format!("{}-{}", unix_ms(), file_name(path.to_str().unwrap_or("f")));
    let url = format!("https://uploads.github.com/repos/{REPO}/releases/{rel_id}/assets?name={name}");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into();
    let mut resp = agent
        .post(&url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .header("Content-Type", "application/octet-stream")
        .send(&bytes[..])
        .map_err(|e| e.to_string())?;
    let v: Value = resp.body_mut().read_json().map_err(|e| e.to_string())?;
    v["browser_download_url"].as_str().map(str::to_string).ok_or_else(|| "no download url".into())
}

fn artifacts_release(token: &str) -> Result<Value, String> {
    match gh(token, "GET", &format!("/repos/{REPO}/releases/tags/{ARTIFACTS_TAG}"), None) {
        Ok(v) => Ok(v),
        Err(_) => gh(
            token,
            "POST",
            &format!("/repos/{REPO}/releases"),
            Some(json!({"tag_name": ARTIFACTS_TAG, "name": "Relay artifacts", "body": "Files uploaded by the phone relay."})),
        ),
    }
}

fn latest_comment_id(token: &str) -> Option<u64> {
    let v = gh(token, "GET", &format!("/repos/{REPO}/issues/{ISSUE}/comments?per_page=100"), None).ok()?;
    v.as_array()?.iter().filter_map(|c| c["id"].as_u64()).max()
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


fn download_file(token: &str, url: &str, dest: &Path) -> Result<u64, String> {
    if let Some(parent) = dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into();
    let mut req = agent.get(url).header("User-Agent", "jadecraft-relay/0.1");
    if url.contains("github.com") || url.contains("githubusercontent.com") {
        req = req.header("Authorization", &format!("Bearer {token}"))
                 .header("Accept", "application/octet-stream");
    }
    let mut resp = req.send_empty().map_err(|e| format!("http get error: {e}"))?;
    let mut reader = resp.into_body().into_reader();
    let mut file = std::fs::File::create(dest).map_err(|e| format!("file create error: {e}"))?;
    let bytes = std::io::copy(&mut reader, &mut file).map_err(|e| format!("copy error: {e}"))?;
    Ok(bytes)
}
