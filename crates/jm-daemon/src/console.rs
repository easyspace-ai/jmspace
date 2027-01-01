//! Management console (`/console`): the daemon's own admin UI,
//! hosted by the daemon itself so a standalone/server deployment
//! is manageable from any browser — the shell settings page is
//! only one client of the same master APIs.
//!
//! Auth: the operator pastes the master token once at
//! `POST /console/login`; the daemon exchanges it for an opaque
//! session id in an HttpOnly, SameSite=Strict cookie (Secure when
//! the request arrived over HTTPS via a reverse proxy). Sessions
//! live in system.db (hashed ids, 7-day expiry) and each carries
//! a CSRF token the page must send as `X-CSRF-Token` on every
//! mutating `/api/console/*` call. Login attempts are rate
//! limited per source IP. With `--no-auth` the console is open
//! (same escape hatch as the rest of the daemon, dev only).
//!
//! The console API is a master-admin surface: data browser
//! (projects/KV/collections/files), app approve/uninstall, jobs,
//! MCP queue/audit, AI config. It reuses the existing master
//! handlers where they exist instead of duplicating logic.

use crate::{
    AppState, ai_chat, ai_config_get, ai_config_post, app_info, err, install, kv_remove, kv_set,
    load_ai_config, mcp, mime_for, query, random_hex, remove_doc, sha256_hex, tasks, token_eq,
    unix_millis, upsert_doc,
};
use axum::{
    Json,
    body::Body,
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jm_contracts::{
    AiChatMessage, AiChatRequest, AiConfigRequest, ApiError, AppApproveRequest,
    AppUninstallRequest, valid_project_id,
};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};

const SESSION_COOKIE: &str = "jm_console";
const SESSION_TTL_SECS: i64 = 7 * 24 * 3600;

fn now_secs() -> i64 {
    (unix_millis() / 1000) as i64
}

fn ensure_tables(state: &AppState) {
    let db = state.system_db.lock().expect("system db");
    let _ = db.execute_batch(
        "CREATE TABLE IF NOT EXISTS console_sessions (
            id_hash TEXT PRIMARY KEY,
            csrf TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        );",
    );
}

/// Failed-login timestamps per source IP (in-memory; a daemon
/// restart clearing it is acceptable for a local admin surface).
fn login_failures() -> &'static Mutex<HashMap<String, Vec<i64>>> {
    static FAILURES: OnceLock<Mutex<HashMap<String, Vec<i64>>>> = OnceLock::new();
    FAILURES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn login_rate_limited(ip: &str) -> bool {
    let now = now_secs();
    let mut map = login_failures().lock().expect("login failures");
    let entry = map.entry(ip.to_string()).or_default();
    entry.retain(|t| now - t < 300);
    entry.len() >= 10
}

fn record_login_failure(ip: &str) {
    login_failures()
        .lock()
        .expect("login failures")
        .entry(ip.to_string())
        .or_default()
        .push(now_secs());
}

fn session_cookie(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';').find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        (k == SESSION_COOKIE).then(|| v.to_string())
    })
}

/// (csrf token) for a valid session cookie, None otherwise.
/// The cookie value is verified against the hashed session ids
/// in system.db (expiry included) — merely presenting a
/// `jm_console=` cookie proves nothing. Other modules that need
/// "is this the operator?" (e.g. backup restore/delete guard)
/// must call this instead of sniffing the Cookie header.
pub(crate) fn valid_session(state: &AppState, headers: &HeaderMap) -> Option<String> {
    if !state.auth.enabled {
        return Some(String::new());
    }
    let id = session_cookie(headers)?;
    ensure_tables(state);
    let db = state.system_db.lock().expect("system db");
    db.query_row(
        "SELECT csrf FROM console_sessions WHERE id_hash = ?1 AND expires_at > ?2",
        rusqlite::params![sha256_hex(id.as_bytes()), now_secs()],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
}

/// Guard for `/api/console/*`: session cookie required; mutating
/// methods additionally require the session's CSRF token header.
pub(crate) async fn console_auth(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let Some(csrf) = valid_session(&state, req.headers()) else {
        return err(StatusCode::UNAUTHORIZED, "未登录 Console").into_response();
    };
    let method = req.method().clone();
    if state.auth.enabled && !matches!(method, axum::http::Method::GET | axum::http::Method::HEAD) {
        let sent = req
            .headers()
            .get("x-csrf-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if !token_eq(sent, &csrf) {
            return err(StatusCode::FORBIDDEN, "CSRF token 缺失或不正确").into_response();
        }
    }
    next.run(req).await
}

pub(crate) async fn console_page() -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(
            "content-security-policy",
            "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
             img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'",
        )
        .body(Body::from(include_str!("console.html")))
        .expect("response")
}

fn cookie_header(value: &str, max_age: i64, headers: &HeaderMap) -> String {
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("https"))
        .unwrap_or(false);
    format!(
        "{SESSION_COOKIE}={value}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age}{}",
        if secure { "; Secure" } else { "" }
    )
}

/// `POST /console/login` {token} — exchange the master token for
/// a session cookie + CSRF token.
pub(crate) async fn login(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Result<Response, (StatusCode, Json<ApiError>)> {
    let ip = addr.ip().to_string();
    if login_rate_limited(&ip) {
        crate::logs::emit(
            &state,
            "warn",
            "console",
            None,
            "Console 登录被限速",
            json!({ "ip": ip }),
        );
        return Err(err(
            StatusCode::TOO_MANY_REQUESTS,
            "登录失败次数过多，请 5 分钟后再试",
        ));
    }
    let token = req
        .get("token")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if state.auth.enabled && !token_eq(token.trim(), &state.auth.master_token) {
        record_login_failure(&ip);
        crate::logs::emit(
            &state,
            "warn",
            "console",
            None,
            "Console 登录失败（主令牌不正确）",
            json!({ "ip": ip }),
        );
        return Err(err(StatusCode::UNAUTHORIZED, "主令牌不正确"));
    }
    ensure_tables(&state);
    let id = random_hex(32);
    let csrf = random_hex(24);
    {
        let db = state.system_db.lock().expect("system db");
        let _ = db.execute(
            "DELETE FROM console_sessions WHERE expires_at <= ?1",
            [now_secs()],
        );
        db.execute(
            "INSERT INTO console_sessions (id_hash, csrf, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                sha256_hex(id.as_bytes()),
                csrf,
                now_secs(),
                now_secs() + SESSION_TTL_SECS
            ],
        )
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    }
    crate::logs::emit(
        &state,
        "info",
        "console",
        None,
        "Console 登录成功",
        json!({ "ip": ip }),
    );
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::SET_COOKIE,
            cookie_header(&id, SESSION_TTL_SECS, &headers),
        )
        .body(Body::from(json!({ "ok": true, "csrf": csrf }).to_string()))
        .expect("response"))
}

pub(crate) async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    crate::logs::emit(
        &state,
        "info",
        "console",
        None,
        "Console 退出登录",
        json!({}),
    );
    if let Some(id) = session_cookie(&headers) {
        ensure_tables(&state);
        let db = state.system_db.lock().expect("system db");
        let _ = db.execute(
            "DELETE FROM console_sessions WHERE id_hash = ?1",
            [sha256_hex(id.as_bytes())],
        );
    }
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::SET_COOKIE, cookie_header("", 0, &headers))
        .body(Body::from(json!({ "ok": true }).to_string()))
        .expect("response")
}

/// `GET /api/console/session` — whoami + CSRF token for the page
/// (after a reload the cookie persists but the CSRF token must
/// be re-fetched; it is only ever returned to a valid session).
pub(crate) async fn session(State(state): State<AppState>, headers: HeaderMap) -> Json<Value> {
    let csrf = valid_session(&state, &headers).unwrap_or_default();
    Json(json!({
        "ok": true,
        "csrf": csrf,
        "auth_enabled": state.auth.enabled,
        "single_domain": state.auth.single_domain,
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

// ---------------------------------------------------------------------------
// Overview + projects
// ---------------------------------------------------------------------------

fn dir_size(path: &std::path::Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total += dir_size(&p);
            } else if let Ok(meta) = entry.metadata() {
                total += meta.len();
            }
        }
    }
    total
}

/// Project ids that have data on disk (plus installed apps, even
/// before first write), with per-project row/file counts.
fn project_stats(state: &AppState) -> Vec<Value> {
    let mut ids: Vec<String> = state.manifests().into_iter().map(|m| m.id).collect();
    let projects_dir = state.data_dir.join("projects");
    if let Ok(entries) = std::fs::read_dir(&projects_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(id) = name.strip_suffix(".db") {
                if valid_project_id(id) && !ids.iter().any(|x| x == id) {
                    ids.push(id.to_string());
                }
            }
        }
    }
    ids.sort();
    ids.into_iter()
        .map(|id| {
            let (kv, docs, files, users) = state
                .with_db(&id, |conn| {
                    let count =
                        |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap_or(0) };
                    Ok((
                        count("SELECT COUNT(*) FROM kv"),
                        count("SELECT COUNT(*) FROM documents"),
                        count("SELECT COUNT(*) FROM files"),
                        count("SELECT COUNT(*) FROM users"),
                    ))
                })
                .unwrap_or((0, 0, 0, 0));
            let db_bytes = std::fs::metadata(projects_dir.join(format!("{id}.db")))
                .map(|m| m.len())
                .unwrap_or(0);
            let files_bytes = dir_size(&projects_dir.join(format!("{id}-files")));
            json!({
                "project": id,
                "kv_count": kv,
                "document_count": docs,
                "file_count": files,
                "user_count": users,
                "db_bytes": db_bytes,
                "files_bytes": files_bytes,
            })
        })
        .collect()
}

pub(crate) async fn overview(State(state): State<AppState>, headers: HeaderMap) -> Json<Value> {
    let apps: Vec<Value> = state
        .manifests()
        .iter()
        .map(|m| serde_json::to_value(app_info(&state, m, &headers)).unwrap_or_default())
        .collect();
    let jobs = tasks::jobs_all(State(state.clone()))
        .await
        .map(|Json(v)| v.get("jobs").cloned().unwrap_or(json!([])))
        .unwrap_or(json!([]));
    let projects = project_stats(&state);
    let ai = load_ai_config(&state.data_dir);
    // Log health (last 24h) for the overview card.
    let (log_errors, log_warns) = {
        let db = state.system_db.lock().expect("system db");
        crate::logs::ensure_table(&db);
        let since = unix_millis() as i64 - 24 * 3600 * 1000;
        let count = |level: &str| -> i64 {
            db.query_row(
                "SELECT COUNT(*) FROM logs WHERE ts >= ?1 AND level = ?2",
                rusqlite::params![since, level],
                |r| r.get(0),
            )
            .unwrap_or(0)
        };
        (count("error"), count("warn"))
    };
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "auth_enabled": state.auth.enabled,
        "single_domain": state.auth.single_domain,
        "data_dir": state.data_dir.to_string_lossy(),
        "apps_dir": state.apps_dir.to_string_lossy(),
        "data_bytes": dir_size(&state.data_dir),
        "apps": apps,
        "projects": projects,
        "jobs": jobs,
        "logs_24h": { "error": log_errors, "warn": log_warns },
        "ai": {
            "configured": ai.is_some(),
            "model": ai.as_ref().map(|c| c.model.clone()),
        },
    }))
}

pub(crate) async fn projects(State(state): State<AppState>) -> Json<Value> {
    Json(json!({ "projects": project_stats(&state) }))
}

// ---------------------------------------------------------------------------
// Data browser: KV / collections / files
// ---------------------------------------------------------------------------

fn check_project(project: &str) -> Result<(), (StatusCode, Json<ApiError>)> {
    if valid_project_id(project) {
        Ok(())
    } else {
        Err(err(StatusCode::BAD_REQUEST, "invalid project id"))
    }
}

pub(crate) async fn kv_entries(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    check_project(&project)?;
    let entries = state.with_db(&project, |conn| {
        let mut stmt = conn
            .prepare("SELECT key, value, updated_at FROM kv ORDER BY key")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        rows.map(|r| {
            r.map_err(|e| e.to_string()).map(|(k, v, at)| {
                json!({
                    "key": k,
                    "value": serde_json::from_str::<Value>(&v).unwrap_or(Value::Null),
                    "updated_at": at,
                })
            })
        })
        .collect::<Result<Vec<_>, _>>()
    })?;
    Ok(Json(json!({ "project": project, "entries": entries })))
}

pub(crate) async fn kv_put(
    State(state): State<AppState>,
    Path((project, key)): Path<(String, String)>,
    Json(req): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    check_project(&project)?;
    let value = req.get("value").cloned().unwrap_or(Value::Null);
    kv_set(&state, &project, &key, &value, None)?;
    Ok(Json(json!({ "ok": true, "key": key, "value": value })))
}

pub(crate) async fn kv_delete(
    State(state): State<AppState>,
    Path((project, key)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    check_project(&project)?;
    if !kv_remove(&state, &project, &key, None)? {
        Err(err(StatusCode::NOT_FOUND, "key not found"))
    } else {
        Ok(Json(json!({ "ok": true })))
    }
}

pub(crate) async fn collections(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    check_project(&project)?;
    let cols = state.with_db(&project, |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT collection, COUNT(*) FROM documents GROUP BY collection ORDER BY collection",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|e| e.to_string())?;
        rows.map(|r| {
            r.map_err(|e| e.to_string())
                .map(|(name, count)| json!({ "collection": name, "count": count }))
        })
        .collect::<Result<Vec<_>, _>>()
    })?;
    Ok(Json(json!({ "project": project, "collections": cols })))
}

#[derive(serde::Deserialize, Default)]
pub(crate) struct DocumentsParams {
    /// Full-text search (FTS5 trigram, see query.rs).
    q: Option<String>,
    /// Single field filter: field + op + value (JSON or raw string).
    field: Option<String>,
    op: Option<String>,
    value: Option<String>,
}

pub(crate) async fn documents(
    State(state): State<AppState>,
    Path((project, collection)): Path<(String, String)>,
    Query(params): Query<DocumentsParams>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    check_project(&project)?;
    if !valid_project_id(&collection) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid collection name"));
    }
    // Search/filter go through the same query engine as the data
    // API (query.rs): q = FTS, field/op/value = field query.
    let outcome = state
        .with_db(&project, |conn| {
            if let Some(q) = params.q.as_deref().filter(|q| !q.trim().is_empty()) {
                query::run_search(
                    conn,
                    &collection,
                    &query::SearchRequest {
                        q: q.to_string(),
                        limit: Some(1000),
                        offset: Some(0),
                    },
                )
            } else if let Some(field) = params.field.as_deref().filter(|f| !f.is_empty()) {
                let raw = params.value.clone().unwrap_or_default();
                let value: Value = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
                query::run_query(
                    conn,
                    &collection,
                    &query::QueryRequest {
                        where_: vec![query::WhereClause {
                            field: field.to_string(),
                            op: params.op.clone().unwrap_or_else(|| "eq".into()),
                            value,
                        }],
                        order_by: Vec::new(),
                        limit: Some(1000),
                        offset: Some(0),
                    },
                )
            } else {
                query::run_query(
                    conn,
                    &collection,
                    &query::QueryRequest {
                        limit: Some(1000),
                        ..Default::default()
                    },
                )
            }
        })
        .map_err(|(status, body)| {
            let msg = body.0.error.clone();
            if status == StatusCode::INTERNAL_SERVER_ERROR
                && (msg.contains("invalid")
                    || msg.contains("unknown op")
                    || msg.contains("needs")
                    || msg.contains("must")
                    || msg.contains("too many"))
            {
                err(StatusCode::BAD_REQUEST, &msg)
            } else {
                (status, body)
            }
        })?;
    let docs: Vec<Value> = outcome
        .documents
        .iter()
        .zip(outcome.meta.iter())
        .map(|(document, (id, updated_at))| {
            json!({ "id": id, "document": document, "updated_at": updated_at })
        })
        .collect();
    Ok(Json(json!({
        "project": project, "collection": collection,
        "documents": docs, "count": outcome.count,
    })))
}

pub(crate) async fn document_put(
    State(state): State<AppState>,
    Path((project, collection, id)): Path<(String, String, String)>,
    Json(document): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    check_project(&project)?;
    if !valid_project_id(&collection) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid collection name"));
    }
    upsert_doc(&state, &project, &collection, &id, &document)?;
    Ok(Json(json!({ "ok": true, "id": id })))
}

pub(crate) async fn document_delete(
    State(state): State<AppState>,
    Path((project, collection, id)): Path<(String, String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    check_project(&project)?;
    if !remove_doc(&state, &project, &collection, &id, None)? {
        Err(err(StatusCode::NOT_FOUND, "document not found"))
    } else {
        Ok(Json(json!({ "ok": true })))
    }
}

pub(crate) async fn files(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    check_project(&project)?;
    let files = state.with_db(&project, |conn| {
        let mut stmt = conn
            .prepare("SELECT id, name, mime, size, created_at FROM files ORDER BY created_at, id")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        rows.map(|r| {
            r.map_err(|e| e.to_string())
                .map(|(id, name, mime, size, at)| {
                    json!({
                        "id": id, "name": name, "mime": mime,
                        "size": size, "created_at": at,
                    })
                })
        })
        .collect::<Result<Vec<_>, _>>()
    })?;
    Ok(Json(json!({ "project": project, "files": files })))
}

/// Download through the session (no token in URL): the console
/// page links here and the cookie authorizes it.
pub(crate) async fn file_download(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Result<Response, (StatusCode, Json<ApiError>)> {
    check_project(&project)?;
    if !crate::valid_file_id(&id) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid file id"));
    }
    let meta = state.with_db(&project, |conn| {
        conn.query_row("SELECT name, mime FROM files WHERE id = ?1", [&id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .optional()
        .map_err(|e| e.to_string())
    })?;
    let Some((name, mime)) = meta else {
        return Err(err(StatusCode::NOT_FOUND, "file not found"));
    };
    let path = state
        .data_dir
        .join("projects")
        .join(format!("{project}-files"))
        .join(&id);
    let bytes =
        std::fs::read(&path).map_err(|_| err(StatusCode::NOT_FOUND, "file content missing"))?;
    let safe_name: String = name
        .chars()
        .map(|c| {
            if c == '"' || c == '\n' || c == '\r' {
                '_'
            } else {
                c
            }
        })
        .collect();
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, mime_for(&name, &mime))
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{safe_name}\""),
        )
        .body(Body::from(bytes))
        .expect("response"))
}

pub(crate) async fn file_delete(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    check_project(&project)?;
    if !crate::valid_file_id(&id) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid file id"));
    }
    let deleted = state.with_db(&project, |conn| {
        conn.execute("DELETE FROM files WHERE id = ?1", [&id])
            .map_err(|e| e.to_string())
    })?;
    if deleted == 0 {
        return Err(err(StatusCode::NOT_FOUND, "file not found"));
    }
    let path = state
        .data_dir
        .join("projects")
        .join(format!("{project}-files"))
        .join(&id);
    let _ = std::fs::remove_file(path);
    Ok(Json(json!({ "ok": true })))
}

// ---------------------------------------------------------------------------
// Apps / jobs / MCP / AI — thin wrappers over the master handlers
// ---------------------------------------------------------------------------

pub(crate) async fn apps(State(state): State<AppState>, headers: HeaderMap) -> Json<Value> {
    let apps: Vec<Value> = state
        .manifests()
        .iter()
        .map(|m| serde_json::to_value(app_info(&state, m, &headers)).unwrap_or_default())
        .collect();
    Json(json!({ "apps": apps }))
}

pub(crate) async fn app_approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(app_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let info = install::approve_app(
        State(state),
        headers,
        Path(app_id),
        Json(AppApproveRequest { permissions: None }),
    )
    .await?;
    Ok(Json(serde_json::to_value(info.0).unwrap_or_default()))
}

pub(crate) async fn app_uninstall(
    State(state): State<AppState>,
    Path(app_id): Path<String>,
    Json(req): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let delete_data = req
        .get("delete_data")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    install::uninstall_app(
        State(state),
        Path(app_id),
        Json(AppUninstallRequest { delete_data }),
    )
    .await
}

pub(crate) async fn jobs(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    tasks::jobs_all(State(state)).await
}

pub(crate) async fn job_create(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<jm_contracts::JobCreateRequest>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let job = tasks::create_job(&state, &project, &req, "console")
        .map_err(|e| err(StatusCode::BAD_REQUEST, &e))?;
    Ok(Json(serde_json::to_value(job).unwrap_or_default()))
}

pub(crate) async fn job_update(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Json(req): Json<jm_contracts::JobUpdateRequest>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let job = tasks::update_job(&state, &project, &id, &req)
        .map_err(|(status, msg)| err(status, &msg))?;
    Ok(Json(serde_json::to_value(job).unwrap_or_default()))
}

pub(crate) async fn job_delete(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    // Manifest jobs would be re-synced within seconds; refuse so
    // the Console does not pretend a delete stuck.
    let jobs = tasks::list_jobs(&state, Some(&project))
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
    if let Some(job) = jobs.iter().find(|j| j.id == id) {
        if job.source == "manifest" {
            return Err(err(
                StatusCode::CONFLICT,
                "manifest 声明的任务请从 APP manifest 移除（此处仅可停用）",
            ));
        }
    }
    tasks::jobs_delete(State(state), Path((project, id))).await?;
    Ok(Json(json!({ "ok": true })))
}

pub(crate) async fn job_run(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let run = tasks::jobs_run(State(state), Path((project, id))).await?;
    Ok(Json(serde_json::to_value(run.0).unwrap_or_default()))
}

pub(crate) async fn job_runs(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let runs = tasks::jobs_runs(
        State(state),
        Path((project, id)),
        axum::extract::Query(tasks::RunsQuery { limit: Some(20) }),
    )
    .await?;
    Ok(Json(serde_json::to_value(runs.0).unwrap_or_default()))
}

pub(crate) async fn mcp_status(State(state): State<AppState>) -> Json<Value> {
    mcp::mcp_status(State(state)).await
}

pub(crate) async fn mcp_config(
    State(state): State<AppState>,
    Json(req): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    mcp::mcp_config(State(state), Json(req)).await
}

pub(crate) async fn mcp_decision(
    State(state): State<AppState>,
    Path((id, decision)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    mcp::mcp_pending_decision(State(state), Path((id, decision))).await
}

pub(crate) async fn ai_config(State(state): State<AppState>) -> Json<Value> {
    let cfg = ai_config_get(State(state)).await;
    Json(serde_json::to_value(cfg.0).unwrap_or_default())
}

pub(crate) async fn ai_config_save(
    State(state): State<AppState>,
    Json(req): Json<AiConfigRequest>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let cfg = ai_config_post(State(state), Json(req)).await?;
    Ok(Json(serde_json::to_value(cfg.0).unwrap_or_default()))
}

pub(crate) async fn ai_test(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let resp = ai_chat(
        State(state),
        axum::extract::Extension(crate::ai::AiCaller::Master),
        Json(AiChatRequest {
            messages: vec![AiChatMessage {
                role: "user".into(),
                content: "只回复两个字：正常".into(),
            }],
            temperature: Some(0.0),
            max_tokens: Some(16),
            profile: None,
        }),
    )
    .await?;
    Ok(Json(json!({
        "ok": true, "model": resp.0.model, "content": resp.0.content,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_parsing() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            "other=1; jm_console=abc123; x=y".parse().unwrap(),
        );
        assert_eq!(session_cookie(&h).as_deref(), Some("abc123"));
        assert_eq!(session_cookie(&HeaderMap::new()), None);
    }

    #[test]
    fn login_rate_limit() {
        let ip = format!("test-{}", random_hex(4));
        assert!(!login_rate_limited(&ip));
        for _ in 0..10 {
            record_login_failure(&ip);
        }
        assert!(login_rate_limited(&ip));
    }
}
