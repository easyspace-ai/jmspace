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
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .ok()?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let (head, body) = raw.split_once("\r\n\r\n")?;
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return None;
    }
    // axum/hyper may use chunked encoding; decode if so.
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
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
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nAuthorization: Bearer {token}\r\n\
         Content-Length: {}\r\n\r\n{json_body}",
        json_body.len()
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let (head, body) = raw.split_once("\r\n\r\n")?;
    let status: u16 = head.split_whitespace().nth(1)?.parse().ok()?;
    let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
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
    let data_dir = std::env::var("JM_DATA_DIR").unwrap_or_else(|_| "jm-data".into());
    let raw = std::fs::read_to_string(PathBuf::from(data_dir).join("master-token")).ok()?;
    let token = raw.trim().to_string();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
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

/// Apps dir for a spawned daemon: env, ./apps, or an ancestor of the
/// shell binary / cwd that contains apps/ (workspace root in dev).
fn find_apps_dir() -> PathBuf {
    if let Ok(p) = std::env::var("JM_APPS_DIR") {
        return PathBuf::from(p);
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
            "找不到 jm-daemon 二进制：请先 cargo build --workspace，或设置 JM_DAEMON_BIN"
                .into(),
        );
        return;
    };
    let apps_dir = find_apps_dir();
    let data_dir = std::env::var("JM_DATA_DIR").unwrap_or_else(|_| "jm-data".into());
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
            &data_dir,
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
                    set_status(
                        "spawned",
                        &origin,
                        format!("daemon 已由外壳拉起 {origin}"),
                    );
                    return;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            set_status(
                "failed",
                &origin,
                format!("daemon 已拉起但 10 秒内 /health 无响应（{}）", bin.display()),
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
