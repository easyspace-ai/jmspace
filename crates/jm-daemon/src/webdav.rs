//! WebDAV backup sync (night slice 22, bitable degradation
//! cleared): push project snapshot packages (`.jmbak`, see
//! backup.rs) to a user-configured WebDAV server (NAS / Nextcloud
//! / Jianguoyun-style), list what's there, and pull a package back
//! into the local backup list (verify-first import, restore stays
//! an explicit separate step).
//!
//! Config is per project, stored daemon-side in
//! `<data-dir>/webdav-<project>.json` (0600, same shape as
//! smtp.json); the password is never echoed back — status only
//! reports `has_password`, and saving with an empty password keeps
//! the stored one. `JM_WEBDAV_URL/USERNAME/PASSWORD/DIR` env wins
//! over the file (single-project deployments).
//!
//! Access rides the existing `data.backup` permission under
//! `/api/projects/{p}/backups/webdav/...` (data_auth kind
//! "backups"), so bitable's manifest needs no new permission.
//!
//! SSRF posture differs from webhooks on purpose: the server is
//! operator-configured (often a LAN NAS), so private/loopback
//! targets are allowed; http(s) only, no credentials in the URL,
//! redirects not followed, Basic auth over the configured scheme.
//! Scheduled sync: optional interval in the config, driven by a
//! daemon loop; each run snapshots then uploads, result recorded
//! back into the config file (`last_sync_at/last_result`) and the
//! unified log.

use crate::{AppState, err, unix_millis};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use jm_contracts::{ApiError, valid_project_id};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

type ApiResult<T> = Result<T, (StatusCode, Json<ApiError>)>;

const MAX_PULL_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Default)]
struct WebDavConfig {
    url: String,
    username: String,
    password: String,
    /// Remote directory under `url` ("" = the url itself).
    dir: String,
    /// 0 = manual only.
    interval_secs: u64,
    last_sync_at: i64,
    last_result: String,
}

fn config_path(state: &AppState, project: &str) -> PathBuf {
    state.data_dir.join(format!("webdav-{project}.json"))
}

fn env_first(names: &[&str]) -> Option<String> {
    names
        .iter()
        .filter_map(|n| std::env::var(n).ok())
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
}

fn load_config(state: &AppState, project: &str) -> WebDavConfig {
    let mut cfg = WebDavConfig::default();
    if let Ok(raw) = std::fs::read_to_string(config_path(state, project)) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            let get = |k: &str| {
                v.get(k)
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            };
            cfg.url = get("url");
            cfg.username = get("username");
            cfg.password = v
                .get("password")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string();
            cfg.dir = get("dir");
            cfg.interval_secs = v.get("interval_secs").and_then(|x| x.as_u64()).unwrap_or(0);
            cfg.last_sync_at = v.get("last_sync_at").and_then(|x| x.as_i64()).unwrap_or(0);
            cfg.last_result = get("last_result");
        }
    }
    if let Some(v) = env_first(&["JM_WEBDAV_URL"]) {
        cfg.url = v;
    }
    if let Some(v) = env_first(&["JM_WEBDAV_USERNAME"]) {
        cfg.username = v;
    }
    if let Some(v) = env_first(&["JM_WEBDAV_PASSWORD"]) {
        cfg.password = v;
    }
    if let Some(v) = env_first(&["JM_WEBDAV_DIR"]) {
        cfg.dir = v;
    }
    cfg
}

fn save_config(state: &AppState, project: &str, cfg: &WebDavConfig) -> Result<(), String> {
    let doc = json!({
        "url": cfg.url,
        "username": cfg.username,
        "password": cfg.password,
        "dir": cfg.dir,
        "interval_secs": cfg.interval_secs,
        "last_sync_at": cfg.last_sync_at,
        "last_result": cfg.last_result,
    });
    let path = config_path(state, project);
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&doc).unwrap_or_default(),
    )
    .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn validate_url(url: &str) -> Result<(), String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or("WebDAV 地址须为 http:// 或 https:// 开头")?;
    if scheme != "http" && scheme != "https" {
        return Err("WebDAV 地址须为 http:// 或 https:// 开头".into());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if authority.is_empty() {
        return Err("WebDAV 地址缺少主机名".into());
    }
    if authority.contains('@') {
        return Err("WebDAV 地址不要内嵌账号密码，请填下面的用户名/密码字段".into());
    }
    Ok(())
}

fn origin_of(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
            format!("{scheme}://{authority}")
        }
        None => url.to_string(),
    }
}

/// Join base url + dir + optional filename into one URL with
/// exactly single slashes between segments.
fn remote_url(cfg: &WebDavConfig, filename: Option<&str>) -> String {
    let mut out = cfg.url.trim_end_matches('/').to_string();
    let dir = cfg.dir.trim_matches('/');
    if !dir.is_empty() {
        out.push('/');
        out.push_str(dir);
    }
    if let Some(name) = filename {
        out.push('/');
        out.push_str(name.trim_start_matches('/'));
    }
    out
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0] as u32,
            *chunk.get(1).unwrap_or(&0) as u32,
            *chunk.get(2).unwrap_or(&0) as u32,
        ];
        let n = (b[0] << 16) | (b[1] << 8) | b[2];
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// One WebDAV request (PROPFIND/MKCOL/PUT/GET). Returns
/// (status, body bytes). Hand-written HTTP/1.1 because ureq
/// rejects non-standard methods (PROPFIND/MKCOL); TLS via the
/// same rustls stack as SMTP. Redirects are not followed: a 3xx
/// is surfaced so a misconfigured path is visible, not silently
/// chased to another host with credentials attached.
fn dav_request(
    cfg: &WebDavConfig,
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    extra_headers: &[(&str, &str)],
) -> Result<(u16, Vec<u8>), String> {
    use std::io::{Read, Write};
    use std::net::ToSocketAddrs;
    let (scheme, rest) = url
        .split_once("://")
        .ok_or("WebDAV 地址须为 http:// 或 https:// 开头")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => (
            h.trim_matches(['[', ']']).to_string(),
            p.parse::<u16>().unwrap_or(0),
        ),
        _ => (
            authority.trim_matches(['[', ']']).to_string(),
            if scheme == "https" { 443 } else { 80 },
        ),
    };
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("WebDAV host 解析失败 {host}:{port}：{e}"))?
        .next()
        .ok_or_else(|| format!("WebDAV host 解析失败 {host}:{port}"))?;
    let tcp = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(15))
        .map_err(|e| format!("WebDAV 连接失败 {host}:{port}：{e}"))?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(60)));
    trait ReadWrite: Read + Write + Send {}
    impl<T: Read + Write + Send> ReadWrite for T {}
    let mut stream: Box<dyn ReadWrite> = if scheme == "https" {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("WebDAV TLS 初始化失败：{e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let server_name = rustls::pki_types::ServerName::try_from(host.clone())
            .map_err(|_| format!("WebDAV host 不是合法 TLS 域名：{host}"))?;
        let conn = rustls::ClientConnection::new(std::sync::Arc::new(config), server_name)
            .map_err(|e| format!("WebDAV TLS 初始化失败：{e}"))?;
        Box::new(rustls::StreamOwned::new(conn, tcp))
    } else {
        Box::new(tcp)
    };
    let payload = body.unwrap_or(&[]);
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nContent-Length: {}\r\n",
        payload.len()
    );
    if !cfg.username.is_empty() {
        let cred = base64_encode(format!("{}:{}", cfg.username, cfg.password).as_bytes());
        head.push_str(&format!("Authorization: Basic {cred}\r\n"));
    }
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(payload))
        .map_err(|e| format!("WebDAV 请求发送失败：{e}"))?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 16384];
    loop {
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("WebDAV 响应读取失败：{e}"))?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        if raw.len() as u64 > MAX_PULL_BYTES + 1024 * 1024 {
            return Err("WebDAV 响应过大".into());
        }
    }
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("WebDAV 响应异常（无头部结束标记）")?;
    let head_text = String::from_utf8_lossy(&raw[..split]).to_string();
    let status: u16 = head_text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or("WebDAV 响应异常（无状态码）")?;
    let mut resp_body = raw[split + 4..].to_vec();
    if head_text
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        resp_body = dechunk(&resp_body);
    }
    Ok((status, resp_body))
}

fn dechunk(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = data;
    loop {
        let Some(pos) = rest.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = String::from_utf8_lossy(&rest[..pos]).to_string();
        let Ok(size) = usize::from_str_radix(size_str.trim().split(';').next().unwrap_or("0"), 16)
        else {
            break;
        };
        if size == 0 {
            break;
        }
        let start = pos + 2;
        let end = (start + size).min(rest.len());
        out.extend_from_slice(&rest[start..end]);
        if end + 2 > rest.len() {
            break;
        }
        rest = &rest[end + 2..];
    }
    out
}

fn ensure_remote_dir(cfg: &WebDavConfig) -> Result<(), String> {
    // MKCOL each missing segment under the base url; 201 created
    // and 405 (already exists, per RFC 4918) are both fine.
    let dir = cfg.dir.trim_matches('/');
    if dir.is_empty() {
        return Ok(());
    }
    let mut acc = cfg.url.trim_end_matches('/').to_string();
    for seg in dir.split('/').filter(|s| !s.is_empty()) {
        acc.push('/');
        acc.push_str(seg);
        let (status, _) = dav_request(cfg, "MKCOL", &acc, None, &[])?;
        if !matches!(status, 201 | 405 | 200 | 204) {
            return Err(format!("WebDAV 建目录失败（{acc} 返回 {status}）"));
        }
    }
    Ok(())
}

/// Snapshot + upload. Shared by manual sync and the scheduler.
fn sync_now(state: &AppState, project: &str) -> Result<Value, String> {
    let mut cfg = load_config(state, project);
    if cfg.url.is_empty() {
        return Err("WebDAV 未配置：请先填写服务器地址".into());
    }
    validate_url(&cfg.url)?;
    let (info, bytes) =
        crate::backup::snapshot_package(state, project, "webdav", "WebDAV 同步快照")?;
    let filename = info["filename"]
        .as_str()
        .unwrap_or("backup.jmbak")
        .to_string();
    ensure_remote_dir(&cfg)?;
    let url = remote_url(&cfg, Some(&filename));
    let (status, _) = dav_request(
        &cfg,
        "PUT",
        &url,
        Some(&bytes),
        &[("Content-Type", "application/octet-stream")],
    )?;
    if !matches!(status, 200 | 201 | 204) {
        return Err(format!("WebDAV 上传失败（PUT 返回 {status}）"));
    }
    cfg.last_sync_at = (unix_millis() / 1000) as i64;
    cfg.last_result = format!("已同步 {filename}（{} 字节）", bytes.len());
    let _ = save_config(state, project, &cfg);
    crate::logs::emit(
        state,
        "info",
        "backup",
        Some(project),
        "WebDAV 备份同步完成",
        json!({ "filename": filename, "size": bytes.len(), "status": status }),
    );
    Ok(json!({
        "ok": true,
        "filename": filename,
        "size": bytes.len(),
        "status": status,
        "backup": info,
    }))
}

fn status_json(state: &AppState, project: &str) -> Value {
    let cfg = load_config(state, project);
    json!({
        "configured": !cfg.url.is_empty(),
        "url": cfg.url,
        "targetOrigin": if cfg.url.is_empty() { Value::Null } else { json!(origin_of(&cfg.url)) },
        "username": cfg.username,
        "has_password": !cfg.password.is_empty(),
        "dir": cfg.dir,
        "interval_secs": cfg.interval_secs,
        "last_sync_at": cfg.last_sync_at,
        "last_result": cfg.last_result,
        "env_override": env_first(&["JM_WEBDAV_URL"]).is_some(),
    })
}

fn check_project(project: &str) -> ApiResult<()> {
    if valid_project_id(project) {
        Ok(())
    } else {
        Err(err(StatusCode::BAD_REQUEST, "invalid project id"))
    }
}

pub(crate) async fn status(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    Ok(Json(status_json(&state, &project)))
}

pub(crate) async fn save(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let get = |k: &str| {
        req.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let mut cfg = load_config(&state, &project);
    cfg.url = get("url");
    if !cfg.url.is_empty() {
        validate_url(&cfg.url).map_err(|e| err(StatusCode::BAD_REQUEST, &e))?;
    }
    cfg.username = get("username");
    // Empty password keeps the stored one (never echoed back).
    let given = req
        .get("password")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    if !given.is_empty() {
        cfg.password = given;
    }
    cfg.dir = get("dir");
    if let Some(secs) = req.get("interval_secs").and_then(|x| x.as_u64()) {
        cfg.interval_secs = if secs == 0 {
            0
        } else {
            secs.clamp(300, 30 * 86400)
        };
    }
    save_config(&state, &project, &cfg).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
    Ok(Json(status_json(&state, &project)))
}

pub(crate) async fn test(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let st = state.clone();
    let proj = project.clone();
    let result = tokio::task::spawn_blocking(move || {
        let cfg = load_config(&st, &proj);
        if cfg.url.is_empty() {
            return Err("WebDAV 未配置：请先填写服务器地址".to_string());
        }
        validate_url(&cfg.url)?;
        let url = remote_url(&cfg, None);
        let (status, _) = dav_request(&cfg, "PROPFIND", &url, None, &[("Depth", "0")])?;
        if matches!(status, 200 | 207) {
            Ok(json!({ "ok": true, "status": status, "message": "连接成功" }))
        } else if status == 404 {
            // Directory not created yet: sync will MKCOL it.
            Ok(json!({ "ok": true, "status": status, "message": "服务器可达，远端目录将在首次同步时创建" }))
        } else if status == 401 || status == 403 {
            Err(format!("WebDAV 认证失败（{status}），请检查用户名/密码"))
        } else {
            Err(format!("WebDAV 连接异常（PROPFIND 返回 {status}）"))
        }
    })
    .await
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    result
        .map(Json)
        .map_err(|e| err(StatusCode::BAD_GATEWAY, &e))
}

pub(crate) async fn sync(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let st = state.clone();
    let proj = project.clone();
    let result = tokio::task::spawn_blocking(move || sync_now(&st, &proj))
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    match result {
        Ok(v) => Ok(Json(v)),
        Err(e) => {
            crate::logs::emit(
                &state,
                "error",
                "backup",
                Some(&project),
                format!("WebDAV 同步失败：{e}"),
                json!({}),
            );
            Err(err(StatusCode::BAD_GATEWAY, &e))
        }
    }
}

/// List `.jmbak` packages in the remote directory (PROPFIND
/// depth 1, hrefs parsed loosely — servers vary in XML shape).
pub(crate) async fn remote_list(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let st = state.clone();
    let proj = project.clone();
    let result = tokio::task::spawn_blocking(move || {
        let cfg = load_config(&st, &proj);
        if cfg.url.is_empty() {
            return Err("WebDAV 未配置：请先填写服务器地址".to_string());
        }
        validate_url(&cfg.url)?;
        let url = remote_url(&cfg, None);
        let (status, body) = dav_request(&cfg, "PROPFIND", &url, None, &[("Depth", "1")])?;
        if status == 404 {
            return Ok(json!({ "files": [] }));
        }
        if !matches!(status, 200 | 207) {
            return Err(format!("WebDAV 列表失败（PROPFIND 返回 {status}）"));
        }
        let text = String::from_utf8_lossy(&body);
        let mut files: Vec<Value> = Vec::new();
        for chunk in text
            .split("<D:response")
            .skip(1)
            .chain(text.split("<d:response").skip(1))
        {
            let href = extract_tag(chunk, "href");
            let Some(href) = href else { continue };
            let name = href
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string();
            if !name.ends_with(".jmbak") {
                continue;
            }
            let size = extract_tag(chunk, "getcontentlength")
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let modified = extract_tag(chunk, "getlastmodified").unwrap_or_default();
            files.push(json!({ "filename": name, "size": size, "modified": modified.trim() }));
        }
        files.sort_by(|a, b| b["filename"].as_str().cmp(&a["filename"].as_str()));
        files.dedup_by(|a, b| a["filename"] == b["filename"]);
        Ok(json!({ "files": files }))
    })
    .await
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    result
        .map(Json)
        .map_err(|e| err(StatusCode::BAD_GATEWAY, &e))
}

fn extract_tag(xml: &str, local: &str) -> Option<String> {
    // Match <D:href>..</D:href>, <d:href>, or bare <href> shapes.
    for prefix in ["D:", "d:", ""] {
        let open = format!("<{prefix}{local}>");
        if let Some(start) = xml.find(&open) {
            let rest = &xml[start + open.len()..];
            let close = format!("</{prefix}{local}>");
            if let Some(end) = rest.find(&close) {
                return Some(rest[..end].to_string());
            }
        }
    }
    None
}

/// Download one remote package and import it into the local
/// backup list (restore remains an explicit separate action).
pub(crate) async fn pull(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let filename = req
        .get("filename")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if filename.is_empty()
        || filename.contains('/')
        || filename.contains("..")
        || !filename.ends_with(".jmbak")
    {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "filename 须为远端 .jmbak 文件名",
        ));
    }
    let st = state.clone();
    let proj = project.clone();
    let result = tokio::task::spawn_blocking(move || {
        let cfg = load_config(&st, &proj);
        if cfg.url.is_empty() {
            return Err("WebDAV 未配置：请先填写服务器地址".to_string());
        }
        validate_url(&cfg.url)?;
        let url = remote_url(&cfg, Some(&filename));
        let (status, body) = dav_request(&cfg, "GET", &url, None, &[])?;
        if status != 200 {
            return Err(format!("WebDAV 下载失败（GET 返回 {status}）"));
        }
        let info = crate::backup::import_bytes(&st, &proj, &body)?;
        Ok(json!({ "ok": true, "filename": filename, "size": body.len(), "backup": info }))
    })
    .await
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    result
        .map(Json)
        .map_err(|e| err(StatusCode::BAD_GATEWAY, &e))
}

/// Daemon loop: scheduled WebDAV sync for projects whose config
/// sets an interval. Scans config files in the data dir; a failed
/// run records `last_result` and retries next interval (no storm).
pub(crate) async fn scheduler_loop(state: AppState) {
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let mut projects: Vec<String> = Vec::new();
        if let Ok(read) = std::fs::read_dir(&state.data_dir) {
            for entry in read.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if let Some(p) = name
                        .strip_prefix("webdav-")
                        .and_then(|n| n.strip_suffix(".json"))
                    {
                        if valid_project_id(p) {
                            projects.push(p.to_string());
                        }
                    }
                }
            }
        }
        let now = (unix_millis() / 1000) as i64;
        for project in projects {
            let cfg = load_config(&state, &project);
            if cfg.url.is_empty() || cfg.interval_secs == 0 {
                continue;
            }
            if cfg.last_sync_at > 0 && now - cfg.last_sync_at < cfg.interval_secs as i64 {
                continue;
            }
            let st = state.clone();
            let proj = project.clone();
            let outcome = tokio::task::spawn_blocking(move || sync_now(&st, &proj)).await;
            if let Ok(Err(e)) = outcome {
                let mut cfg = load_config(&state, &project);
                cfg.last_sync_at = now;
                cfg.last_result = format!("定时同步失败：{e}");
                let _ = save_config(&state, &project, &cfg);
                crate::logs::emit(
                    &state,
                    "error",
                    "backup",
                    Some(&project),
                    format!("WebDAV 定时同步失败：{e}"),
                    json!({}),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_url_joins() {
        let cfg = WebDavConfig {
            url: "https://dav.example.com/remote.php/dav/files/u/".into(),
            dir: "/jmspace/bitable/".into(),
            ..Default::default()
        };
        assert_eq!(
            remote_url(&cfg, Some("bitable-x.jmbak")),
            "https://dav.example.com/remote.php/dav/files/u/jmspace/bitable/bitable-x.jmbak"
        );
        assert_eq!(
            remote_url(&cfg, None),
            "https://dav.example.com/remote.php/dav/files/u/jmspace/bitable"
        );
    }

    #[test]
    fn url_validation() {
        assert!(validate_url("https://dav.example.com/x").is_ok());
        assert!(validate_url("http://192.168.1.10:5005/dav").is_ok());
        assert!(validate_url("ftp://x").is_err());
        assert!(validate_url("https://user:pass@dav.example.com").is_err());
    }

    #[test]
    fn propfind_href_extract() {
        let xml = "<D:response><D:href>/dav/bitable-a.jmbak</D:href>\
                   <D:propstat><D:prop><D:getcontentlength>123</D:getcontentlength>\
                   </D:prop></D:propstat></D:response>";
        assert_eq!(extract_tag(xml, "href").unwrap(), "/dav/bitable-a.jmbak");
        assert_eq!(extract_tag(xml, "getcontentlength").unwrap(), "123");
    }
}
