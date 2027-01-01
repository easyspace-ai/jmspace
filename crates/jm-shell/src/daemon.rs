//! Daemon supervision: the shell ensures a jm-daemon is reachable
//! before opening the launcher, spawning one if needed, and stops
//! only the daemon it spawned when the shell exits.
//!
//! The shell talks to the daemon over plain HTTP only; it never
//! links daemon internals. Config via env:
//!   JM_DAEMON_URL   daemon origin; if set, never spawn (remote mode)
//!   JM_DAEMON_BIN   explicit jm-daemon binary path
//!   JM_APPS_DIR     apps dir passed to a spawned daemon
//!   JM_DATA_DIR     data dir passed to a spawned daemon

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const DEFAULT_ORIGIN: &str = "http://127.0.0.1:8787";

#[derive(Clone, Debug, serde::Serialize)]
pub struct DaemonStatus {
    /// "spawned" | "external" | "remote" | "failed"
    pub state: String,
    pub origin: String,
    pub message: String,
}

fn status_slot() -> &'static Mutex<DaemonStatus> {
    static STATUS: OnceLock<Mutex<DaemonStatus>> = OnceLock::new();
    STATUS.get_or_init(|| {
        Mutex::new(DaemonStatus {
            state: "failed".into(),
            origin: DEFAULT_ORIGIN.into(),
            message: "daemon 尚未启动".into(),
        })
    })
}

pub fn status() -> DaemonStatus {
    status_slot().lock().expect("daemon status").clone()
}

fn set_status(state: &str, origin: &str, message: String) {
    *status_slot().lock().expect("daemon status") = DaemonStatus {
        state: state.into(),
        origin: origin.into(),
        message,
    };
}

fn child_slot() -> &'static Mutex<Option<Child>> {
    static CHILD: OnceLock<Mutex<Option<Child>>> = OnceLock::new();
    CHILD.get_or_init(|| Mutex::new(None))
}

/// Local data directory: `JM_DATA_DIR` or the platform per-user
/// default (same resolution as the daemon's own default, so the
/// shell and a spawned daemon always agree).
pub fn data_dir() -> PathBuf {
    jm_contracts::default_data_dir()
}

pub fn origin() -> String {
    std::env::var("JM_DAEMON_URL")
        .unwrap_or_else(|_| DEFAULT_ORIGIN.to_string())
        .trim_end_matches('/')
        .to_string()
}

/// Minimal HTTP/1.1 GET against the daemon; returns the body on 200.
pub fn http_get(origin: &str, path: &str) -> Option<String> {
    let authority = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))?
        .trim_end_matches('/');
    let mut stream = TcpStream::connect(authority).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .ok()?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let (head, body) = raw.split_once("\r\n\r\n")?;
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return None;
    }
    // axum/hyper may use chunked encoding; decode if so.
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        return Some(dechunk(body));
    }
    Some(body.to_string())
}

/// Minimal HTTP/1.1 POST with a bearer token; returns (status, body).
/// Used by the Agent sidebar's save-to-bitable tool: the shell (not
/// any page) holds the token and performs the write.
pub fn http_post_json(
    origin: &str,
    path: &str,
    token: &str,
    json_body: &str,
) -> Option<(u16, String)> {
    http_post_json_timeout(origin, path, token, json_body, 5)
}

/// Same as `http_post_json` with a caller-chosen timeout (the AI
/// gateway can take as long as the model does).
pub fn http_post_json_timeout(
    origin: &str,
    path: &str,
    token: &str,
    json_body: &str,
    timeout_secs: u64,
) -> Option<(u16, String)> {
    http_request_json("POST", origin, path, token, json_body, timeout_secs)
}

/// Minimal HTTP/1.1 request with a bearer token + JSON body;
/// returns (status, body). Shell-side only (master token).
pub fn http_request_json(
    method: &str,
    origin: &str,
    path: &str,
    token: &str,
    json_body: &str,
    timeout_secs: u64,
) -> Option<(u16, String)> {
    let authority = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))?
        .trim_end_matches('/');
    let mut stream = TcpStream::connect(authority).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(timeout_secs)))
        .ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(timeout_secs)))
        .ok()?;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nAuthorization: Bearer {token}\r\n\
         Content-Length: {}\r\n\r\n{json_body}",
        json_body.len()
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let (head, body) = raw.split_once("\r\n\r\n")?;
    let status: u16 = head.split_whitespace().nth(1)?.parse().ok()?;
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(body)
    } else {
        body.to_string()
    };
    Some((status, body))
}

/// Master token for shell-initiated daemon writes. Local mode: read
/// `<data-dir>/master-token` (the shell spawned or shares the local
/// daemon). Remote mode: JM_MASTER_TOKEN env, else None and the
/// caller must surface an explicit error. The token is only ever
/// held by this Rust process — never injected into any page.
pub fn master_token() -> Option<String> {
    if let Ok(t) = std::env::var("JM_MASTER_TOKEN") {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    if std::env::var_os("JM_DAEMON_URL").is_some() {
        return None; // remote daemon: token file is not ours to read
    }
    let raw = std::fs::read_to_string(data_dir().join("master-token")).ok()?;
    let token = raw.trim().to_string();
    if token.is_empty() { None } else { Some(token) }
}

/// Byte-level variant of `http_request_json` for the Playground
/// proxy (file downloads are binary). Returns
/// (status, content_type, body_bytes).
pub fn http_request_full(
    method: &str,
    origin: &str,
    path: &str,
    token: &str,
    json_body: &str,
    timeout_secs: u64,
    user_session: Option<&str>,
) -> Option<(u16, String, Vec<u8>)> {
    let authority = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))?
        .trim_end_matches('/');
    let mut stream = TcpStream::connect(authority).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(timeout_secs)))
        .ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(timeout_secs)))
        .ok()?;
    // End-user session from Playground base.auth, forwarded so
    // require_auth projects can be exercised. Header value is
    // daemon-issued hex; strip anything that could break framing.
    let session_header = match user_session {
        Some(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') => {
            format!("X-JM-User-Session: {v}\r\n")
        }
        _ => String::new(),
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nAuthorization: Bearer {token}\r\n\
         {session_header}Content-Length: {}\r\n\r\n{json_body}",
        json_body.len()
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw: Vec<u8> = Vec::new();
    stream.read_to_end(&mut raw).ok()?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let status: u16 = head.split_whitespace().nth(1)?.parse().ok()?;
    let content_type = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("content-type") {
                Some(v.trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_default();
    let body = &raw[split..];
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk_bytes(body)
    } else {
        body.to_vec()
    };
    Some((status, content_type, body))
}

fn dechunk_bytes(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let Some(nl) = rest.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let Ok(size) = usize::from_str_radix(String::from_utf8_lossy(&rest[..nl]).trim(), 16)
        else {
            break;
        };
        let tail = &rest[nl + 2..];
        if size == 0 || tail.len() < size {
            break;
        }
        out.extend_from_slice(&tail[..size]);
        rest = tail[size..].strip_prefix(b"\r\n").unwrap_or(&tail[size..]);
    }
    out
}

fn dechunk(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    loop {
        let Some((size_line, tail)) = rest.split_once("\r\n") else {
            break;
        };
        let Ok(size) = usize::from_str_radix(size_line.trim(), 16) else {
            break;
        };
        if size == 0 || tail.len() < size {
            break;
        }
        out.push_str(&tail[..size]);
        rest = tail[size..].strip_prefix("\r\n").unwrap_or(&tail[size..]);
    }
    out
}

fn health_ok(origin: &str) -> bool {
    http_get(origin, "/health")
        .map(|b| b.contains("\"status\":\"ok\"") || b.contains("\"status\": \"ok\""))
        .unwrap_or(false)
}

/// Fetch the app registry from the daemon (empty on failure).
pub fn fetch_registry(origin: &str) -> Vec<jm_contracts::AppInfo> {
    http_get(origin, "/api/apps")
        .and_then(|b| serde_json::from_str::<jm_contracts::AppRegistryResponse>(&b).ok())
        .map(|r| r.apps)
        .unwrap_or_default()
}

fn daemon_binary_name() -> &'static str {
    if cfg!(windows) {
        "jm-daemon.exe"
    } else {
        "jm-daemon"
    }
}

/// Locate the jm-daemon binary: explicit env, next to the shell
/// binary (packaged layout / cargo target dir), bundle-relative
/// spots, then PATH.
fn find_daemon_binary() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("JM_DAEMON_BIN") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let name = daemon_binary_name();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // Sibling (target/debug, target/bundle, install dir) and
            // macOS bundle layout (Contents/MacOS -> Contents/Resources
            // or ../Helpers are packaging choices; check the common ones).
            for cand in [
                dir.join(name),
                dir.join("..").join(name),
                dir.join("../Resources").join(name),
                dir.join("../Helpers").join(name),
            ] {
                if cand.is_file() {
                    return Some(cand);
                }
            }
            // Dev layout: walk up from target/debug to workspace root.
            let mut anc = dir.to_path_buf();
            for _ in 0..4 {
                for profile in ["debug", "release"] {
                    let cand = anc.join("target").join(profile).join(name);
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
                if !anc.pop() {
                    break;
                }
            }
        }
    }
    // PATH lookup.
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Apps dir for a spawned daemon: env, packaged layout next to the
/// shell binary (install dir `apps/`, macOS bundle
/// `Contents/Resources/apps`), ./apps, or an ancestor of the shell
/// binary / cwd that contains apps/ (workspace root in dev).
pub fn find_apps_dir() -> PathBuf {
    if let Ok(p) = std::env::var("JM_APPS_DIR") {
        return PathBuf::from(p);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for cand in [
                dir.join("apps"),
                dir.join("../Resources/apps"),
                dir.join("../apps"),
            ] {
                if cand.is_dir() {
                    return cand;
                }
            }
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut dir = cwd.clone();
    loop {
        if dir.join("apps").is_dir() {
            return dir.join("apps");
        }
        if !dir.pop() {
            break;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(|p| p.to_path_buf());
        while let Some(d) = dir {
            if d.join("apps").is_dir() {
                return d.join("apps");
            }
            dir = d.parent().map(|p| p.to_path_buf());
        }
    }
    cwd.join("apps")
}

/// Ensure a daemon answers /health at the configured origin.
/// Spawns one (and remembers it for shutdown) unless JM_DAEMON_URL
/// points at a remote daemon or one is already running.
pub fn ensure_daemon() {
    let origin = origin();
    if std::env::var_os("JM_DAEMON_URL").is_some() {
        if health_ok(&origin) {
            set_status("remote", &origin, format!("已连接远程 daemon {origin}"));
        } else {
            set_status(
                "failed",
                &origin,
                format!("远程 daemon {origin} 无响应（JM_DAEMON_URL 已配置，不拉起本地 daemon）"),
            );
        }
        return;
    }
    if health_ok(&origin) {
        set_status("external", &origin, format!("daemon 已在运行 {origin}"));
        return;
    }
    let Some(bin) = find_daemon_binary() else {
        set_status(
            "failed",
            &origin,
            "找不到 jm-daemon 二进制：请先 cargo build --workspace，或设置 JM_DAEMON_BIN".into(),
        );
        return;
    };
    let apps_dir = find_apps_dir();
    let data_dir = data_dir();
    // First run: create the data directory up front so a failure
    // here is reported plainly instead of as a daemon timeout.
    if let Err(e) = std::fs::create_dir_all(&data_dir) {
        set_status(
            "failed",
            &origin,
            format!("无法创建数据目录 {}：{e}", data_dir.display()),
        );
        return;
    }
    let addr = origin
        .strip_prefix("http://")
        .unwrap_or("127.0.0.1:8787")
        .to_string();
    match Command::new(&bin)
        .args([
            "--addr",
            &addr,
            "--apps-dir",
            &apps_dir.to_string_lossy(),
            "--data-dir",
            &data_dir.to_string_lossy(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => {
            *child_slot().lock().expect("daemon child") = Some(child);
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if health_ok(&origin) {
                    set_status("spawned", &origin, format!("daemon 已由外壳拉起 {origin}"));
                    return;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            set_status(
                "failed",
                &origin,
                format!(
                    "daemon 已拉起但 10 秒内 /health 无响应（{}）",
                    bin.display()
                ),
            );
        }
        Err(e) => {
            set_status(
                "failed",
                &origin,
                format!("拉起 daemon 失败（{}）：{e}", bin.display()),
            );
        }
    }
}

/// Stop the daemon if (and only if) this shell spawned it.
pub fn stop_spawned_daemon() {
    if let Some(mut child) = child_slot().lock().expect("daemon child").take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Master-token POST to the daemon, parsed JSON on 2xx, explicit
/// error otherwise. Used by launcher install/approve/uninstall
/// and the Agent app actions; the token never enters any page.
pub fn master_post(
    path: &str,
    body: &serde_json::Value,
    timeout_secs: u64,
) -> Result<serde_json::Value, String> {
    let Some(token) = master_token() else {
        return Err(
            "无法取得 daemon 主令牌（远程 daemon 需设置 JM_MASTER_TOKEN），此操作不可用"
                .to_string(),
        );
    };
    let (status, resp) =
        http_post_json_timeout(&origin(), path, &token, &body.to_string(), timeout_secs)
            .ok_or_else(|| "daemon 无响应".to_string())?;
    let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap_or_default();
    if (200..300).contains(&status) {
        Ok(parsed)
    } else {
        let detail = parsed
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or(&resp)
            .to_string();
        Err(format!("{detail}（HTTP {status}）"))
    }
}

/// Master-token GET returning parsed JSON (settings prefill).
/// None when no master token is available (remote daemon without
/// JM_MASTER_TOKEN) or the daemon does not answer.
pub fn master_get(path: &str) -> Option<serde_json::Value> {
    let token = master_token()?;
    let (status, resp) = http_request_json("GET", &origin(), path, &token, "", 5)?;
    if !(200..300).contains(&status) {
        return None;
    }
    serde_json::from_str(&resp).ok()
}

/// Locate the jm-mcp binary for the settings page's client-config
/// snippet: explicit env, next to the shell binary (packaged
/// layout), bundle-relative spots, dev target dirs, then PATH
/// name as a last resort (the snippet still works if jm-mcp is
/// installed on PATH).
pub fn mcp_command() -> String {
    if let Ok(p) = std::env::var("JM_MCP_BIN") {
        if !p.trim().is_empty() {
            return p;
        }
    }
    let name = if cfg!(windows) {
        "jm-mcp.exe"
    } else {
        "jm-mcp"
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for cand in [
                dir.join(name),
                dir.join("..").join(name),
                dir.join("../Resources").join(name),
                dir.join("../Helpers").join(name),
            ] {
                if cand.is_file() {
                    return cand.to_string_lossy().into_owned();
                }
            }
            let mut anc = dir.to_path_buf();
            for _ in 0..4 {
                for profile in ["debug", "release"] {
                    let cand = anc.join("target").join(profile).join(name);
                    if cand.is_file() {
                        return cand.to_string_lossy().into_owned();
                    }
                }
                if !anc.pop() {
                    break;
                }
            }
        }
    }
    name.to_string()
}

/// Settings snapshot for the launcher: version, data/apps dirs,
/// and AI config state (never the key). Fetched by the shell so
/// the page needs no daemon connection of its own.
pub fn settings_json() -> serde_json::Value {
    let apps_dir = find_apps_dir();
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "data_dir": data_dir().to_string_lossy(),
        "apps_dir": apps_dir.to_string_lossy(),
        "apps_dir_exists": apps_dir.is_dir(),
        "ai": master_get("/api/ai/config"),
        "mcp_command": mcp_command(),
    })
}

/// Live health probe for the settings page (parsed /health body,
/// None when the daemon does not answer).
pub fn health_json() -> Option<serde_json::Value> {
    http_get(&origin(), "/health").and_then(|b| serde_json::from_str(&b).ok())
}

/// Capability tokens for Playground projects, cached host-side.
/// Approval changes rotate an app's token; the proxy refetches on
/// a 401, so a stale entry self-heals.
fn playground_token_cache()
-> &'static Mutex<std::collections::HashMap<String, (String, Vec<String>, bool)>> {
    static CACHE: OnceLock<Mutex<std::collections::HashMap<String, (String, Vec<String>, bool)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Resolve (token, approved permissions, is_app) for a Playground
/// project via the daemon's master-only endpoint. The token stays
/// in this process; only permissions reach the page.
pub fn playground_token(
    project: &str,
    force_refresh: bool,
) -> Result<(String, Vec<String>, bool), String> {
    if !force_refresh {
        if let Some(hit) = playground_token_cache()
            .lock()
            .expect("playground token cache")
            .get(project)
        {
            return Ok(hit.clone());
        }
    }
    let v = master_post(
        "/api/playground/token",
        &serde_json::json!({ "project": project }),
        10,
    )?;
    let token = v
        .get("token")
        .and_then(|t| t.as_str())
        .ok_or("daemon 未返回能力令牌")?
        .to_string();
    let permissions: Vec<String> = v
        .get("permissions")
        .and_then(|p| serde_json::from_value(p.clone()).ok())
        .unwrap_or_default();
    let is_app = v.get("is_app").and_then(|b| b.as_bool()).unwrap_or(false);
    playground_token_cache()
        .lock()
        .expect("playground token cache")
        .insert(
            project.to_string(),
            (token.clone(), permissions.clone(), is_app),
        );
    Ok((token, permissions, is_app))
}

/// Per-app origin URL derived from the daemon origin:
/// `http://127.0.0.1:8787` -> `http://<app>.localhost:8787/`.
/// Registry `entry_url` already carries this; this is the
/// fallback when only an app id is known.
pub fn app_url(app: &str) -> String {
    let origin = origin();
    let (scheme, authority) = origin
        .split_once("://")
        .unwrap_or(("http", origin.as_str()));
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => (h, Some(p)),
        _ => (authority, None),
    };
    let base = if matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]") {
        "localhost".to_string()
    } else if let Some(rest) = host.strip_suffix(".localhost") {
        let _ = rest;
        "localhost".to_string()
    } else {
        match host.split_once('.') {
            Some((_, rest)) if rest.contains('.') => rest.to_string(),
            _ => host.to_string(),
        }
    };
    match port {
        Some(port) => format!("{scheme}://{app}.{base}:{port}/"),
        None => format!("{scheme}://{app}.{base}/"),
    }
}

/// Stream an SSE endpoint (realtime) over a raw socket, invoking
/// `on_frame(event, data)` per frame until the stream ends, the
/// stop flag is set, or an error occurs. Returns the last event
/// id seen so the caller can reconnect with Last-Event-ID replay.
/// Plain HTTP only (the shell's daemon link is loopback/remote
/// http, same as every other call in this module).
pub fn stream_sse(
    origin: &str,
    path: &str,
    token: &str,
    user_session: Option<&str>,
    last_event_id: Option<u64>,
    stop: &std::sync::atomic::AtomicBool,
    on_frame: &mut dyn FnMut(&str, &str),
) -> Result<Option<u64>, String> {
    let authority = origin
        .strip_prefix("http://")
        .ok_or("daemon origin 不是 http://，实时订阅不可用")?
        .trim_end_matches('/');
    let session_header = match user_session {
        Some(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') => {
            format!("X-JM-User-Session: {v}\r\n")
        }
        _ => String::new(),
    };
    let last_header = match last_event_id {
        Some(id) => format!("Last-Event-ID: {id}\r\n"),
        None => String::new(),
    };
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\
         Accept: text/event-stream\r\nAuthorization: Bearer {token}\r\n\
         {session_header}{last_header}\r\n"
    );
    stream_sse_req(origin, &req, last_event_id, stop, on_frame)
}

/// POST variant for the AI gateway stream (`/api/ai/chat/stream`):
/// same SSE frame parsing, JSON body, no replay.
pub fn stream_sse_post(
    origin: &str,
    path: &str,
    token: &str,
    json_body: &str,
    on_frame: &mut dyn FnMut(&str, &str),
) -> Result<(), String> {
    let authority = origin
        .strip_prefix("http://")
        .ok_or("daemon origin 不是 http://，AI 流式不可用")?
        .trim_end_matches('/');
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\
         Accept: text/event-stream\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nAuthorization: Bearer {token}\r\n\r\n{json_body}",
        json_body.len()
    );
    let stop = std::sync::atomic::AtomicBool::new(false);
    stream_sse_req(origin, &req, None, &stop, on_frame).map(|_| ())
}

fn stream_sse_req(
    origin: &str,
    req: &str,
    last_event_id: Option<u64>,
    stop: &std::sync::atomic::AtomicBool,
    on_frame: &mut dyn FnMut(&str, &str),
) -> Result<Option<u64>, String> {
    use std::sync::atomic::Ordering;
    let authority = origin
        .strip_prefix("http://")
        .ok_or("daemon origin 不是 http://，流式订阅不可用")?
        .trim_end_matches('/');
    let mut stream = TcpStream::connect(authority).map_err(|e| format!("连接 daemon 失败：{e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .map_err(|e| e.to_string())?;
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;

    let mut raw: Vec<u8> = Vec::new(); // undecoded bytes
    let mut body: Vec<u8> = Vec::new(); // decoded body bytes
    let mut head_done = false;
    let mut chunked = false;
    let mut last_id = last_event_id;
    let mut buf = [0u8; 8192];
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(last_id);
        }
        match stream.read(&mut buf) {
            Ok(0) => return Ok(last_id), // server closed (e.g. slow-consumer drop)
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(format!("读取实时流失败：{e}")),
        }
        if !head_done {
            let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4) else {
                continue;
            };
            let head = String::from_utf8_lossy(&raw[..split]).to_string();
            let status: u16 = head
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if status != 200 {
                // Error body (JSON) usually rides in the same
                // packet; surface its message when present.
                let tail = String::from_utf8_lossy(&raw[split..]).to_string();
                let detail = tail
                    .find('{')
                    .and_then(|i| serde_json::from_str::<serde_json::Value>(&tail[i..]).ok())
                    .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
                    .unwrap_or_default();
                return Err(if detail.is_empty() {
                    format!("流式请求被拒绝（HTTP {status}）")
                } else {
                    format!("AI 网关错误（HTTP {status}）：{detail}")
                });
            }
            chunked = head
                .to_ascii_lowercase()
                .contains("transfer-encoding: chunked");
            raw.drain(..split);
            head_done = true;
        }
        if chunked {
            // Incremental dechunk: consume complete chunks only.
            loop {
                let Some(nl) = raw.windows(2).position(|w| w == b"\r\n") else {
                    break;
                };
                let Ok(size) =
                    usize::from_str_radix(String::from_utf8_lossy(&raw[..nl]).trim(), 16)
                else {
                    return Err("实时流分块编码损坏".into());
                };
                if size == 0 {
                    return Ok(last_id);
                }
                if raw.len() < nl + 2 + size + 2 {
                    break; // wait for the rest of this chunk
                }
                body.extend_from_slice(&raw[nl + 2..nl + 2 + size]);
                raw.drain(..nl + 2 + size + 2);
            }
        } else {
            body.append(&mut raw);
        }
        // Split complete SSE frames.
        while let Some(pos) = body.windows(2).position(|w| w == b"\n\n") {
            let frame: Vec<u8> = body.drain(..pos + 2).collect();
            let text = String::from_utf8_lossy(&frame);
            let mut event = "message";
            let mut data = String::new();
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("event:") {
                    event = v.trim();
                } else if let Some(v) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(v.trim_start());
                } else if let Some(v) = line.strip_prefix("id:") {
                    if let Ok(id) = v.trim().parse::<u64>() {
                        last_id = Some(id);
                    }
                }
            }
            if !data.is_empty() {
                on_frame(event, &data);
            }
        }
        if body.len() > 1_048_576 {
            return Err("实时流帧过大，已断开".into());
        }
    }
}
