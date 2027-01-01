//! Project API keys (server-side credentials, Appwrite-style).
//!
//! An API key is a long-lived, revocable credential bound to one
//! project and a scope subset of the known capability permissions
//! (`data.kv`, `data.collections`, `files`, `functions`, `ai.chat`,
//! `tasks`, `data.backup`). It exists so server-side callers
//! (scripts, other services, CI) never need the master token or an
//! app capability token: create a key in the Console, hand it to
//! the caller, revoke it when done.
//!
//! Format: `jm_key_` + 64 hex chars (256 bits). The plaintext is
//! shown exactly once at creation; only its SHA-256 hash is stored
//! (`system.db` `api_keys`), together with a recognizable prefix
//! (`jm_key_ab12cd34`) and the last 4 chars for identification in
//! lists/logs. Revocation and expiry take effect immediately —
//! every request re-checks the row.
//!
//! Semantics vs the other credentials:
//! - Project binding is hard: a key for project A used against
//!   project B is 403, and a scope the key does not hold is 403.
//!   Unknown / revoked / expired keys are 401.
//! - `require_auth` bypass: an API key is a *machine* credential,
//!   so it bypasses the end-user login gate of its project (like
//!   the master token does), but only within its scopes. This is
//!   deliberate — server callers have no human session — and is
//!   why keys must be treated as secrets and scoped narrowly.
//! - API keys cannot manage API keys, approve/install apps, or
//!   touch Console/MCP surfaces: those stay master-token /
//!   Console-session only.
//!
//! Audit: create / revoke / use / denied events go to the unified
//! log (source `apikey`) with key id, name, prefix and last4 —
//! never the plaintext (the log scrubber also redacts the
//! `jm_key_…` shape anywhere it appears).

use crate::{AppState, err, random_hex, sha256_hex, unix_millis};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use jm_contracts::{ApiError, KNOWN_PERMISSIONS, normalize_permission, valid_project_id};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) const KEY_PREFIX: &str = "jm_key_";

fn now_secs() -> i64 {
    (unix_millis() / 1000) as i64
}

#[derive(Clone, Debug)]
pub(crate) struct ApiKeyInfo {
    pub id: String,
    pub project: String,
    pub name: String,
    pub prefix: String,
    pub last4: String,
    pub scopes: Vec<String>,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

impl ApiKeyInfo {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "project": self.project,
            "name": self.name,
            "prefix": self.prefix,
            "last4": self.last4,
            "scopes": self.scopes,
            "created_at": self.created_at,
            "expires_at": self.expires_at,
            "last_used_at": self.last_used_at,
            "revoked_at": self.revoked_at,
            "status": if self.revoked_at.is_some() {
                "revoked"
            } else if self.expires_at.is_some_and(|e| e <= now_secs()) {
                "expired"
            } else {
                "active"
            },
        })
    }

    pub(crate) fn has_scope(&self, required: &str) -> bool {
        self.scopes.iter().any(|s| s == required)
    }
}

fn ensure_table(state: &AppState) {
    let db = state.system_db.lock().expect("system db");
    let _ = db.execute_batch(
        "CREATE TABLE IF NOT EXISTS api_keys (
            id TEXT PRIMARY KEY,
            project TEXT NOT NULL,
            name TEXT NOT NULL,
            prefix TEXT NOT NULL,
            last4 TEXT NOT NULL,
            key_hash TEXT NOT NULL UNIQUE,
            scopes TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER,
            last_used_at INTEGER,
            revoked_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_api_keys_project ON api_keys(project, created_at);",
    );
}

fn row_to_info(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApiKeyInfo> {
    let scopes_raw: String = row.get(6)?;
    Ok(ApiKeyInfo {
        id: row.get(0)?,
        project: row.get(1)?,
        name: row.get(2)?,
        prefix: row.get(3)?,
        last4: row.get(4)?,
        scopes: serde_json::from_str(&scopes_raw).unwrap_or_default(),
        created_at: row.get(7)?,
        expires_at: row.get(8)?,
        last_used_at: row.get(9)?,
        revoked_at: row.get(10)?,
    })
}

const COLUMNS: &str = "id, project, name, prefix, last4, key_hash, scopes, created_at, expires_at, last_used_at, revoked_at";

fn audit(state: &AppState, level: &str, info: &ApiKeyInfo, message: &str, meta: Value) {
    crate::logs::emit(
        state,
        level,
        "apikey",
        Some(&info.project),
        message.to_string(),
        json!({
            "key_id": info.id,
            "key_name": info.name,
            "prefix": info.prefix,
            "last4": info.last4,
            "detail": meta,
        }),
    );
}

// ---------------------------------------------------------------------------
// Authentication (used by data_auth / fn_auth / ai_auth / realtime)
// ---------------------------------------------------------------------------

pub(crate) enum KeyAuth {
    /// Valid key; caller still checks project + scope.
    Ok(Box<ApiKeyInfo>),
    /// Token is not an API key at all.
    NotAKey,
    /// API-key-shaped but unknown / revoked / expired.
    Invalid(&'static str),
}

/// Resolve a bearer token as an API key. On success updates
/// `last_used_at` (throttled to once a minute per key).
pub(crate) fn authenticate_key(state: &AppState, token: &str) -> KeyAuth {
    if !token.starts_with(KEY_PREFIX) {
        return KeyAuth::NotAKey;
    }
    ensure_table(state);
    let hash = sha256_hex(token.as_bytes());
    let found = {
        let db = state.system_db.lock().expect("system db");
        db.query_row(
            &format!("SELECT {COLUMNS} FROM api_keys WHERE key_hash = ?1"),
            rusqlite::params![hash],
            row_to_info,
        )
        .optional()
        .ok()
        .flatten()
    };
    let Some(info) = found else {
        crate::logs::emit(
            state,
            "warn",
            "apikey",
            None,
            "api key rejected: unknown key",
            json!({}),
        );
        return KeyAuth::Invalid("invalid api key");
    };
    if info.revoked_at.is_some() {
        audit(state, "warn", &info, "api key rejected: revoked", json!({}));
        return KeyAuth::Invalid("api key revoked");
    }
    if info.expires_at.is_some_and(|e| e <= now_secs()) {
        audit(state, "warn", &info, "api key rejected: expired", json!({}));
        return KeyAuth::Invalid("api key expired");
    }
    let now = now_secs();
    if info.last_used_at.is_none_or(|t| now - t >= 60) {
        let db = state.system_db.lock().expect("system db");
        let _ = db.execute(
            "UPDATE api_keys SET last_used_at = ?1 WHERE id = ?2",
            rusqlite::params![now, info.id],
        );
    }
    KeyAuth::Ok(Box::new(info))
}

/// Shared gate for project-scoped surfaces (data / fn): checks
/// project binding + scope, audits use/denial. `Ok(())` means the
/// request may proceed (require_auth user gate bypassed by design).
pub(crate) fn authorize_project_key(
    state: &AppState,
    info: &ApiKeyInfo,
    project: &str,
    required_scope: &str,
) -> Result<(), (StatusCode, Json<ApiError>)> {
    if info.project != project {
        audit(
            state,
            "warn",
            info,
            "api key denied: cross-project use",
            json!({ "target_project": project, "required_scope": required_scope }),
        );
        return Err(err(
            StatusCode::FORBIDDEN,
            "api key may only access its own project",
        ));
    }
    if !info.has_scope(required_scope) {
        audit(
            state,
            "warn",
            info,
            "api key denied: scope not granted",
            json!({ "required_scope": required_scope }),
        );
        return Err(err(
            StatusCode::FORBIDDEN,
            "api key scope does not include the required permission",
        ));
    }
    audit(
        state,
        "info",
        info,
        "api key used",
        json!({ "required_scope": required_scope }),
    );
    Ok(())
}

/// Gate for the AI gateway (no project in the path): scope only.
pub(crate) fn authorize_ai_key(
    state: &AppState,
    info: &ApiKeyInfo,
) -> Result<(), (StatusCode, Json<ApiError>)> {
    if !info.has_scope("ai.chat") {
        audit(
            state,
            "warn",
            info,
            "api key denied: scope not granted",
            json!({ "required_scope": "ai.chat" }),
        );
        return Err(err(
            StatusCode::FORBIDDEN,
            "api key scope does not include ai.chat",
        ));
    }
    audit(
        state,
        "info",
        info,
        "api key used",
        json!({ "required_scope": "ai.chat" }),
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Management (Console session or master token only — routes enforce)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct CreateKeyRequest {
    pub name: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Unix seconds; null/absent = never expires (unless
    /// `expires_in_days` is given).
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub expires_in_days: Option<i64>,
}

fn check_project(project: &str) -> Result<(), (StatusCode, Json<ApiError>)> {
    if valid_project_id(project) {
        Ok(())
    } else {
        Err(err(StatusCode::BAD_REQUEST, "invalid project id"))
    }
}

pub(crate) async fn list_keys(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    check_project(&project)?;
    ensure_table(&state);
    let keys = {
        let db = state.system_db.lock().expect("system db");
        let mut stmt = db
            .prepare(&format!(
                "SELECT {COLUMNS} FROM api_keys WHERE project = ?1 ORDER BY created_at DESC"
            ))
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
        let rows = stmt
            .query_map(rusqlite::params![project], row_to_info)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
        rows.filter_map(|r| r.ok()).collect::<Vec<_>>()
    };
    Ok(Json(json!({
        "project": project,
        "available_scopes": KNOWN_PERMISSIONS,
        "api_keys": keys.iter().map(|k| k.to_json()).collect::<Vec<_>>(),
    })))
}

pub(crate) async fn create_key(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<CreateKeyRequest>,
) -> Response {
    if let Err(e) = check_project(&project) {
        return e.into_response();
    }
    let name = req.name.trim().to_string();
    if name.is_empty() || name.chars().count() > 80 {
        return err(StatusCode::BAD_REQUEST, "名称不能为空且不超过 80 个字符").into_response();
    }
    let mut scopes: Vec<String> = Vec::new();
    for raw in &req.scopes {
        let scope = normalize_permission(raw);
        if !KNOWN_PERMISSIONS.contains(&scope.as_str()) {
            return err(StatusCode::BAD_REQUEST, &format!("unknown scope: {raw}")).into_response();
        }
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    if scopes.is_empty() {
        return err(StatusCode::BAD_REQUEST, "至少选择一个 scope").into_response();
    }
    let now = now_secs();
    let expires_at = match (req.expires_at, req.expires_in_days) {
        (Some(_), Some(_)) => {
            return err(
                StatusCode::BAD_REQUEST,
                "expires_at 与 expires_in_days 只能给一个",
            )
            .into_response();
        }
        (Some(ts), None) => Some(ts),
        (None, Some(days)) => {
            if !(1..=3650).contains(&days) {
                return err(StatusCode::BAD_REQUEST, "expires_in_days 须在 1..=3650")
                    .into_response();
            }
            Some(now + days * 86_400)
        }
        (None, None) => None,
    };
    if expires_at.is_some_and(|e| e <= now) {
        return err(StatusCode::BAD_REQUEST, "过期时间必须在未来").into_response();
    }

    ensure_table(&state);
    let plaintext = format!("{KEY_PREFIX}{}", random_hex(32));
    let info = ApiKeyInfo {
        id: format!("key_{}", random_hex(8)),
        project: project.clone(),
        name,
        prefix: plaintext[..KEY_PREFIX.len() + 8].to_string(),
        last4: plaintext[plaintext.len() - 4..].to_string(),
        scopes,
        created_at: now,
        expires_at,
        last_used_at: None,
        revoked_at: None,
    };
    {
        let db = state.system_db.lock().expect("system db");
        if let Err(e) = db.execute(
            "INSERT INTO api_keys (id, project, name, prefix, last4, key_hash, scopes, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                info.id,
                info.project,
                info.name,
                info.prefix,
                info.last4,
                sha256_hex(plaintext.as_bytes()),
                serde_json::to_string(&info.scopes).unwrap_or_else(|_| "[]".into()),
                info.created_at,
                info.expires_at,
            ],
        ) {
            return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()).into_response();
        }
    }
    audit(
        &state,
        "info",
        &info,
        "api key created",
        json!({ "scopes": info.scopes, "expires_at": info.expires_at }),
    );
    // The plaintext leaves the daemon exactly here, exactly once.
    (
        StatusCode::CREATED,
        Json(json!({ "key": plaintext, "api_key": info.to_json() })),
    )
        .into_response()
}

pub(crate) async fn revoke_key(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    if let Err(e) = check_project(&project) {
        return e.into_response();
    }
    ensure_table(&state);
    let now = now_secs();
    let info = {
        let db = state.system_db.lock().expect("system db");
        let found = db
            .query_row(
                &format!("SELECT {COLUMNS} FROM api_keys WHERE id = ?1 AND project = ?2"),
                rusqlite::params![id, project],
                row_to_info,
            )
            .optional()
            .ok()
            .flatten();
        if let Some(info) = &found {
            if info.revoked_at.is_none() {
                let _ = db.execute(
                    "UPDATE api_keys SET revoked_at = ?1 WHERE id = ?2",
                    rusqlite::params![now, id],
                );
            }
        }
        found
    };
    let Some(mut info) = info else {
        return err(StatusCode::NOT_FOUND, "api key not found").into_response();
    };
    if info.revoked_at.is_none() {
        info.revoked_at = Some(now);
        audit(&state, "warn", &info, "api key revoked", json!({}));
    }
    Json(json!({ "api_key": info.to_json() })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_check_is_exact() {
        let info = ApiKeyInfo {
            id: "key_x".into(),
            project: "crm".into(),
            name: "ci".into(),
            prefix: "jm_key_ab12cd34".into(),
            last4: "wxyz".into(),
            scopes: vec!["data.kv".into(), "ai.chat".into()],
            created_at: 0,
            expires_at: None,
            last_used_at: None,
            revoked_at: None,
        };
        assert!(info.has_scope("data.kv"));
        assert!(!info.has_scope("data.collections"));
        // List JSON never carries hash/plaintext fields.
        let v = info.to_json();
        assert!(v.get("key").is_none());
        assert!(v.get("key_hash").is_none());
        assert_eq!(v["status"], "active");
    }
}
