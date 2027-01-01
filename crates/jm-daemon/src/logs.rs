//! Unified observability log (`system.db` `logs` table).
//!
//! Every operationally interesting event lands in one place so the
//! Console log page (and `GET /api/logs` for the master token) can
//! answer "what happened, where, for which project" without
//! grepping stderr: HTTP requests (method/path/status/duration,
//! never query strings, headers or bodies), JS function
//! `base.log`, task run outcomes, MCP audit entries, end-user
//! auth events (register/login success+failure/logout/password),
//! console login, and backup create/restore/import/delete.
//!
//! Writes never block the caller: `emit` sanitizes + truncates,
//! then `try_send`s into a bounded channel; a dedicated writer
//! thread batches inserts into its own SQLite connection and
//! prunes to a row cap (ring retention, `JM_LOG_MAX_ROWS`,
//! default 50_000). A full channel or a failing disk drops log
//! lines instead of failing business requests — logging is
//! best-effort by design. The query surface is management-only
//! (console session or master token); the app SDK gets no log
//! access, so one app cannot read another app's operational data.
//!
//! Redaction: meta values under sensitive keys (token / password /
//! secret / authorization / cookie / api_key / …) are replaced,
//! and message/meta strings have `Bearer …` credentials and
//! `key=value` secrets scrubbed. Callers additionally never pass
//! request bodies, query strings or credential material.

use crate::{AppState, err, unix_millis};
use axum::{
    Json,
    extract::{Query, Request, State},
    http::StatusCode,
    middleware::Next,
    response::Response,
};
use jm_contracts::ApiError;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::Instant;

pub(crate) const LEVELS: [&str; 4] = ["debug", "info", "warn", "error"];
pub(crate) const SOURCES: [&str; 12] = [
    "http", "function", "task", "mcp", "auth", "console", "backup", "app", "system", "apikey",
    "fork", "security",
];

const DEFAULT_MAX_ROWS: i64 = 50_000;
const CHANNEL_CAP: usize = 8192;
const BATCH_MAX: usize = 256;
const MESSAGE_MAX_CHARS: usize = 2000;
const META_MAX_CHARS: usize = 4000;

#[derive(Clone, Debug)]
pub(crate) struct LogEntry {
    pub ts_ms: i64,
    pub level: String,
    pub source: String,
    pub project: Option<String>,
    pub message: String,
    pub meta: Value,
}

/// Cloneable, non-blocking handle stored in `AppState`.
#[derive(Clone)]
pub(crate) struct LogSink {
    tx: SyncSender<LogEntry>,
    pub max_rows: i64,
}

impl LogSink {
    fn send(&self, entry: LogEntry) {
        // Full channel => drop the line, never block the caller.
        let _ = self.tx.try_send(entry);
    }
}

fn max_rows_from_env() -> i64 {
    std::env::var("JM_LOG_MAX_ROWS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|n| *n >= 100)
        .unwrap_or(DEFAULT_MAX_ROWS)
}

pub(crate) fn ensure_table(conn: &Connection) {
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts INTEGER NOT NULL,
            level TEXT NOT NULL,
            source TEXT NOT NULL,
            project TEXT,
            message TEXT NOT NULL,
            meta TEXT NOT NULL DEFAULT '{}'
        );
        CREATE INDEX IF NOT EXISTS idx_logs_ts ON logs(ts);
        CREATE INDEX IF NOT EXISTS idx_logs_source_ts ON logs(source, ts);
        CREATE INDEX IF NOT EXISTS idx_logs_level_ts ON logs(level, ts);
        CREATE INDEX IF NOT EXISTS idx_logs_project_ts ON logs(project, ts);",
    );
}

/// Start the writer thread against `<data-dir>/system.db` and
/// return the sink. The writer owns a second connection (WAL +
/// busy_timeout) so batch inserts never contend with the
/// request-path `system_db` mutex.
pub(crate) fn init(data_dir: &std::path::Path) -> LogSink {
    let max_rows = max_rows_from_env();
    let (tx, rx) = sync_channel::<LogEntry>(CHANNEL_CAP);
    let db_path = data_dir.join("system.db");
    std::thread::Builder::new()
        .name("jm-log-writer".into())
        .spawn(move || {
            let conn = match Connection::open(&db_path) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("log writer: cannot open {}: {e}", db_path.display());
                    // Drain so senders never see a dead channel
                    // as anything worse than dropped lines.
                    while rx.recv().is_ok() {}
                    return;
                }
            };
            let _ = conn.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000; PRAGMA synchronous=NORMAL;",
            );
            ensure_table(&conn);
            let mut since_prune: usize = 0;
            loop {
                let first = match rx.recv() {
                    Ok(e) => e,
                    Err(_) => return, // all sinks dropped: daemon exiting
                };
                let mut batch = vec![first];
                // Short coalescing window: batch bursts (request
                // storms) into one transaction.
                let deadline = Instant::now() + std::time::Duration::from_millis(50);
                while batch.len() < BATCH_MAX {
                    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(e) => batch.push(e),
                        Err(_) => break,
                    }
                }
                since_prune += batch.len();
                let prune = since_prune >= 128;
                if prune {
                    since_prune = 0;
                }
                // Any failure here is swallowed: logging must not
                // take the daemon down with it.
                let _ = write_batch(&conn, &batch, if prune { Some(max_rows) } else { None });
            }
        })
        .expect("spawn log writer");
    LogSink { tx, max_rows }
}

/// Insert one batch in a transaction; optionally prune to the
/// newest `max_rows` rows (ring retention). Split out for tests.
pub(crate) fn write_batch(
    conn: &Connection,
    batch: &[LogEntry],
    prune_to: Option<i64>,
) -> Result<(), String> {
    ensure_table(conn);
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO logs (ts, level, source, project, message, meta)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(|e| e.to_string())?;
        for e in batch {
            stmt.execute(rusqlite::params![
                e.ts_ms,
                e.level,
                e.source,
                e.project,
                e.message,
                e.meta.to_string()
            ])
            .map_err(|e| e.to_string())?;
        }
    }
    if let Some(max) = prune_to {
        tx.execute(
            "DELETE FROM logs WHERE id NOT IN
             (SELECT id FROM logs ORDER BY id DESC LIMIT ?1)",
            [max],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Sanitizing
// ---------------------------------------------------------------------------

fn sensitive_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    [
        "token",
        "password",
        "passwd",
        "secret",
        "authorization",
        "cookie",
        "api_key",
        "apikey",
        "credential",
        "session",
        "private_key",
    ]
    .iter()
    .any(|s| k.contains(s))
}

/// Scrub credential-shaped substrings from free text: `Bearer x`,
/// `password=x`, `token: x`, `jm_master_…` master tokens.
pub(crate) fn scrub_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < text.len() {
        // Master-token / API-key shape anywhere in the text.
        if lower[i..].starts_with("jm_master_") || lower[i..].starts_with("jm_key_") {
            out.push_str("[redacted]");
            i += if lower[i..].starts_with("jm_master_") {
                "jm_master_".len()
            } else {
                "jm_key_".len()
            };
            while i < text.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            continue;
        }
        let mut scrubbed = false;
        for key in [
            "bearer ",
            "password=",
            "password:",
            "token=",
            "token:",
            "secret=",
            "secret:",
            "api_key=",
            "api_key:",
            "authorization:",
            "cookie:",
        ] {
            if lower[i..].starts_with(key) {
                out.push_str(&text[i..i + key.len()]);
                i += key.len();
                while i < text.len() && bytes[i] == b' ' {
                    out.push(' ');
                    i += 1;
                }
                out.push_str("[redacted]");
                if matches!(key, "authorization:" | "cookie:") {
                    // Header values contain spaces ("Bearer x",
                    // "a=1; b=2"): scrub to end of line.
                    while i < text.len() && !matches!(bytes[i], b'\n' | b'\r') {
                        i += 1;
                    }
                } else {
                    // Skip the credential value (up to whitespace
                    // or a JSON/quote delimiter).
                    while i < text.len()
                        && !matches!(
                            bytes[i],
                            b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b',' | b';'
                        )
                    {
                        i += 1;
                    }
                }
                scrubbed = true;
                break;
            }
        }
        if scrubbed {
            continue;
        }
        let ch_len = text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        out.push_str(&text[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn sanitize_meta(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    if sensitive_key(k) {
                        (k.clone(), Value::String("[redacted]".into()))
                    } else {
                        (k.clone(), sanitize_meta(v))
                    }
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(sanitize_meta).collect()),
        Value::String(s) => Value::String(scrub_text(s)),
        other => other.clone(),
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max_chars).collect();
        t.push('…');
        t
    }
}

/// The one entry point every producer uses. Fire-and-forget.
pub(crate) fn emit(
    state: &AppState,
    level: &str,
    source: &str,
    project: Option<&str>,
    message: impl Into<String>,
    meta: Value,
) {
    let level = if LEVELS.contains(&level) {
        level
    } else {
        "info"
    };
    let mut meta = sanitize_meta(&meta);
    if meta.to_string().chars().count() > META_MAX_CHARS {
        meta = json!({ "truncated": true });
    }
    state.logs.send(LogEntry {
        ts_ms: unix_millis() as i64,
        level: level.to_string(),
        source: source.to_string(),
        project: project.map(|p| p.to_string()),
        message: truncate(&scrub_text(&message.into()), MESSAGE_MAX_CHARS),
        meta,
    });
}

// ---------------------------------------------------------------------------
// HTTP request logging middleware
// ---------------------------------------------------------------------------

/// Project segment of the known API shapes, for filtering.
fn project_of_path(path: &str) -> Option<String> {
    let seg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match seg.as_slice() {
        ["api", "projects", p, ..] => Some(p.to_string()),
        ["api", "backups", p, ..] => Some(p.to_string()),
        ["api", "console", "backups", p, ..] => Some(p.to_string()),
        ["api", "console", "projects", p, ..] => Some(p.to_string()),
        _ => None,
    }
}

/// Log API + console-auth requests (method, path, status,
/// duration, project). Path only — query strings can carry
/// `?token=` file credentials and are never recorded; headers
/// and bodies are never touched. Static app assets and /health
/// are skipped (noise), as is the log query endpoint itself so
/// Console auto-refresh does not feed itself.
pub(crate) async fn request_log(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let started = Instant::now();
    let resp = next.run(req).await;
    let loggable =
        (path.starts_with("/api/") || path == "/console/login" || path == "/console/logout")
            && path != "/api/console/logs"
            && path != "/api/logs";
    if loggable {
        let status = resp.status().as_u16();
        let level = if status >= 500 {
            "error"
        } else if status >= 400 {
            "warn"
        } else {
            "info"
        };
        let duration_ms = started.elapsed().as_millis() as i64;
        emit(
            &state,
            level,
            "http",
            project_of_path(&path).as_deref(),
            format!("{method} {path} {status} {duration_ms}ms"),
            json!({ "method": method.as_str(), "path": path, "status": status, "duration_ms": duration_ms }),
        );
    }
    resp
}

// ---------------------------------------------------------------------------
// Query API (console session / master token only — see routers)
// ---------------------------------------------------------------------------

fn like_escape(q: &str) -> String {
    q.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Accept unix millis; values that look like seconds are scaled.
fn norm_ts(v: i64) -> i64 {
    if v > 0 && v < 100_000_000_000 {
        v * 1000
    } else {
        v
    }
}

/// `GET /api/console/logs` + `GET /api/logs`
/// ?level=&source=&project=&q=&from=&to=&limit=&offset=
/// Newest first. `from`/`to` are unix millis (seconds accepted).
pub(crate) async fn query_logs(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let level = params
        .get("level")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(l) = &level {
        if !LEVELS.contains(&l.as_str()) {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "level 须为 debug/info/warn/error",
            ));
        }
    }
    let source = params
        .get("source")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let project = params
        .get("project")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let q = params
        .get("q")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let from = params
        .get("from")
        .and_then(|v| v.parse::<i64>().ok())
        .map(norm_ts);
    let to = params
        .get("to")
        .and_then(|v| v.parse::<i64>().ok())
        .map(norm_ts);
    let limit = params
        .get("limit")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(100)
        .clamp(1, 500);
    let offset = params
        .get("offset")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);

    let mut clauses: Vec<String> = Vec::new();
    let mut args: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(l) = &level {
        clauses.push("level = ?".into());
        args.push(l.clone().into());
    }
    if let Some(s) = &source {
        clauses.push("source = ?".into());
        args.push(s.clone().into());
    }
    if let Some(p) = &project {
        clauses.push("project = ?".into());
        args.push(p.clone().into());
    }
    if let Some(q) = &q {
        clauses.push("(message LIKE ? ESCAPE '\\' OR meta LIKE ? ESCAPE '\\')".into());
        let pat = format!("%{}%", like_escape(q));
        args.push(pat.clone().into());
        args.push(pat.into());
    }
    if let Some(f) = from {
        clauses.push("ts >= ?".into());
        args.push(f.into());
    }
    if let Some(t) = to {
        clauses.push("ts <= ?".into());
        args.push(t.into());
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };

    let db = state.system_db.lock().expect("system db");
    ensure_table(&db);
    let total: i64 = db
        .query_row(
            &format!("SELECT COUNT(*) FROM logs {where_sql}"),
            rusqlite::params_from_iter(args.iter()),
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut stmt = db
        .prepare(&format!(
            "SELECT id, ts, level, source, project, message, meta
             FROM logs {where_sql} ORDER BY id DESC LIMIT ? OFFSET ?"
        ))
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let mut all_args = args.clone();
    all_args.push(limit.into());
    all_args.push(offset.into());
    let rows = stmt
        .query_map(rusqlite::params_from_iter(all_args.iter()), |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "ts": r.get::<_, i64>(1)?,
                "level": r.get::<_, String>(2)?,
                "source": r.get::<_, String>(3)?,
                "project": r.get::<_, Option<String>>(4)?,
                "message": r.get::<_, String>(5)?,
                "meta": serde_json::from_str::<Value>(&r.get::<_, String>(6)?)
                    .unwrap_or_else(|_| json!({})),
            }))
        })
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let logs: Vec<Value> = rows.filter_map(|r| r.ok()).collect();

    // Facets for the Console filter chips (last 24h counts).
    let since = unix_millis() as i64 - 24 * 3600 * 1000;
    let mut by_level = json!({});
    if let Ok(mut s) = db.prepare("SELECT level, COUNT(*) FROM logs WHERE ts >= ?1 GROUP BY level")
    {
        if let Ok(iter) = s.query_map([since], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        }) {
            for (k, v) in iter.flatten() {
                by_level[k] = json!(v);
            }
        }
    }
    let mut by_source = json!({});
    if let Ok(mut s) =
        db.prepare("SELECT source, COUNT(*) FROM logs WHERE ts >= ?1 GROUP BY source")
    {
        if let Ok(iter) = s.query_map([since], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        }) {
            for (k, v) in iter.flatten() {
                by_source[k] = json!(v);
            }
        }
    }

    Ok(Json(json!({
        "logs": logs,
        "total": total,
        "limit": limit,
        "offset": offset,
        "max_rows": state.logs.max_rows,
        "levels": LEVELS,
        "sources": SOURCES,
        "last_24h": { "by_level": by_level, "by_source": by_source },
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(i: i64) -> LogEntry {
        LogEntry {
            ts_ms: 1_700_000_000_000 + i,
            level: "info".into(),
            source: "http".into(),
            project: Some("demo".into()),
            message: format!("line {i}"),
            meta: json!({ "i": i }),
        }
    }

    #[test]
    fn ring_retention_prunes_to_cap() {
        let conn = Connection::open_in_memory().unwrap();
        let batch: Vec<LogEntry> = (0..250).map(entry).collect();
        write_batch(&conn, &batch, Some(100)).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 100);
        // Newest survive.
        let newest: String = conn
            .query_row(
                "SELECT message FROM logs ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(newest, "line 249");
        let oldest: String = conn
            .query_row(
                "SELECT message FROM logs ORDER BY id ASC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(oldest, "line 150");
    }

    #[test]
    fn scrub_removes_credentials() {
        assert_eq!(
            scrub_text("Authorization: Bearer abc123 rest"),
            "Authorization: [redacted]"
        );
        assert!(!scrub_text("cookie: jm_console=abc; other=1").contains("abc"));
        assert!(!scrub_text("login password=hunter2 ok").contains("hunter2"));
        assert!(!scrub_text("tok jm_master_deadbeefcafe end").contains("deadbeef"));
        assert_eq!(scrub_text("普通日志 line 42"), "普通日志 line 42");
    }

    #[test]
    fn sanitize_meta_redacts_sensitive_keys() {
        let v = sanitize_meta(&json!({
            "email": "a@b.c",
            "password": "hunter2",
            "nested": { "api_key": "sk-x", "status": 200 },
            "note": "Bearer abc123"
        }));
        let s = v.to_string();
        assert!(!s.contains("hunter2") && !s.contains("sk-x") && !s.contains("abc123"));
        assert!(s.contains("a@b.c") && s.contains("200"));
    }

    #[test]
    fn project_extraction() {
        assert_eq!(
            project_of_path("/api/projects/bitable/kv/x").as_deref(),
            Some("bitable")
        );
        assert_eq!(
            project_of_path("/api/console/projects/notes/users").as_deref(),
            Some("notes")
        );
        assert_eq!(project_of_path("/api/apps"), None);
        assert_eq!(project_of_path("/health"), None);
    }
}
