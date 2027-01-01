//! End-user authentication (Appwrite-style, per project).
//!
//! Each project has its own user store inside its SQLite file
//! (`users` + `user_sessions` tables next to kv/documents), so
//! accounts never leak across projects and a project backup or
//! migration carries its users with it. Email + password, with
//! email verification and password reset by mail (night slice
//! 20), OAuth2/OIDC login (night slice 21, see oauth.rs).
//!
//! Verification / reset tokens: opaque, only their SHA-256 hash
//! is stored (`auth_tokens`), single-use, expiring (verify 24h,
//! reset 1h); issuing a new one invalidates earlier ones for the
//! same purpose. Mail goes through the messaging SMTP pipeline.
//! Policies (Console, per project): registration open / invite /
//! closed, and email verification off / optional (login allowed,
//! account flagged unverified) / required (login blocked until
//! verified). Degradation without SMTP is explicit: `required`
//! only bites when SMTP is configured (otherwise nobody could
//! ever verify), the first user and Console-created users are
//! born verified, and the Console can verify / reset manually.
//!
//! Passwords: argon2id (OWASP parameters m=19 MiB, t=2, p=1),
//! stored as PHC strings. Sessions: opaque random tokens, only
//! their SHA-256 hash is stored, 7-day expiry, revocable
//! (logout, password change/reset, disable all revoke).
//!
//! Roles: `admin` / `member`. The first user created in a
//! project — whether by self-registration or from the Console —
//! becomes `admin`; later registrations are `member`, and the
//! Console can promote/demote. The last enabled admin cannot be
//! demoted or disabled (lockout guard).
//!
//! How this composes with the existing token model:
//! - The app capability token still gates *which app* may call
//!   the data API and with which manifest permissions.
//! - `require_auth` (manifest flag, overridable per project in
//!   the Console) additionally gates *which human* is using the
//!   app: data/fn/ai calls must then also carry a valid user
//!   session (HttpOnly cookie `jm_user_<project>`, or the
//!   `X-JM-User-Session` header for SDK/non-browser clients).
//!   Off by default, so the local desktop base is undisturbed.
//! - The master token bypasses the user gate (admin tooling,
//!   Console data browser, MCP approvals already sit behind it).
//! - Auth endpoints themselves require the app (or master) token
//!   bound to the project: anyone who can open the app page has
//!   that token, but random internet callers without it cannot
//!   register accounts or probe logins.

use crate::{
    AppState, Caller, authenticate, err, err_code, random_hex, request_token, sha256_hex,
    unix_millis,
};
use argon2::password_hash::SaltString;
use argon2::{Algorithm, Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version};
use axum::{
    Json,
    body::Body,
    extract::{ConnectInfo, Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jm_contracts::{ApiError, valid_project_id};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};

pub(crate) const SESSION_TTL_SECS: i64 = 7 * 24 * 3600;
const LOGIN_FAIL_LIMIT: usize = 10;
const REGISTER_LIMIT: usize = 20;
const RATE_WINDOW_SECS: i64 = 300;

fn now_secs() -> i64 {
    (unix_millis() / 1000) as i64
}

#[derive(Clone, Debug)]
pub(crate) struct UserInfo {
    pub id: String,
    pub email: String,
    pub role: String,
    pub disabled: bool,
    pub created_at: i64,
    pub email_verified: bool,
}

impl UserInfo {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "email": self.email,
            "role": self.role,
            "disabled": self.disabled,
            "created_at": self.created_at,
            "email_verified": self.email_verified,
        })
    }
}

type ApiResult<T> = Result<T, (StatusCode, Json<ApiError>)>;

/// Run a closure against the project DB where the closure itself
/// returns a domain error (status + message) instead of the
/// generic 500 `with_db` produces for storage failures.
fn db<T>(
    state: &AppState,
    project: &str,
    f: impl FnOnce(&rusqlite::Connection) -> Result<T, (StatusCode, String)>,
) -> ApiResult<T> {
    match state.with_db(project, |conn| Ok(f(conn))) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err((status, msg))) => Err(err(status, &msg)),
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------
// Password hashing (argon2id)
// ---------------------------------------------------------------------------

fn argon2() -> Argon2<'static> {
    // OWASP cheat-sheet parameters for argon2id.
    let params = Params::new(19_456, 2, 1, Some(32)).expect("argon2 params");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

pub(crate) fn hash_password(password: &str) -> Result<String, String> {
    let salt_bytes = (0..16)
        .map(|_| u8::from_str_radix(&random_hex(1), 16).unwrap_or(0))
        .collect::<Vec<u8>>();
    let salt = SaltString::encode_b64(&salt_bytes).map_err(|e| e.to_string())?;
    argon2()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| e.to_string())
}

fn verify_password(password: &str, phc: &str) -> bool {
    let Ok(hash) = PasswordHash::new(phc) else {
        return false;
    };
    // Parameters travel inside the PHC string, so verification
    // stays correct if the defaults above are raised later.
    Argon2::default()
        .verify_password(password.as_bytes(), &hash)
        .is_ok()
}

/// A real argon2id hash of a throwaway password, verified against
/// when the email does not exist so login timing does not reveal
/// whether an account exists.
fn dummy_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| hash_password(&random_hex(16)).unwrap_or_default())
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

pub(crate) fn normalize_email(raw: &str) -> Option<String> {
    let email = raw.trim().to_ascii_lowercase();
    if email.len() > 254 || email.contains(char::is_whitespace) {
        return None;
    }
    let (local, domain) = email.split_once('@')?;
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || !(domain.contains('.') || domain == "localhost")
        || domain.starts_with('.')
        || domain.ends_with('.')
    {
        return None;
    }
    Some(email)
}

fn validate_password(password: &str) -> Result<(), (StatusCode, String)> {
    let n = password.chars().count();
    if !(8..=128).contains(&n) {
        return Err((
            StatusCode::BAD_REQUEST,
            "密码长度须在 8..=128 个字符".to_string(),
        ));
    }
    Ok(())
}

fn valid_role(role: &str) -> bool {
    matches!(role, "admin" | "member")
}

// ---------------------------------------------------------------------------
// require_auth setting (Console override > manifest flag > off)
// ---------------------------------------------------------------------------

fn ensure_settings_table(state: &AppState) {
    let db = state.system_db.lock().expect("system db");
    let _ = db.execute_batch(
        "CREATE TABLE IF NOT EXISTS project_auth_settings (
            project TEXT PRIMARY KEY,
            require_auth INTEGER NOT NULL DEFAULT 0,
            registration TEXT NOT NULL DEFAULT 'open',
            verify_policy TEXT NOT NULL DEFAULT 'optional',
            updated_at INTEGER NOT NULL DEFAULT (unixepoch())
        );",
    );
    // Columns added in night slice 20; migrate older system.db.
    for (col, ddl) in [
        (
            "registration",
            "ALTER TABLE project_auth_settings ADD COLUMN registration TEXT NOT NULL DEFAULT 'open'",
        ),
        (
            "verify_policy",
            "ALTER TABLE project_auth_settings ADD COLUMN verify_policy TEXT NOT NULL DEFAULT 'optional'",
        ),
    ] {
        let has: bool = db
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('project_auth_settings') WHERE name = ?1",
                [col],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        if !has {
            let _ = db.execute(ddl, []);
        }
    }
}

/// Per-project auth policy (Console-managed).
#[derive(Clone, Debug)]
pub(crate) struct AuthPolicy {
    /// Console override; None = fall back to the manifest flag.
    pub require_auth: Option<bool>,
    /// "open" | "invite" | "closed"
    pub registration: String,
    /// "off" | "optional" | "required"
    pub verify_policy: String,
}

pub(crate) fn policy(state: &AppState, project: &str) -> AuthPolicy {
    ensure_settings_table(state);
    let stored = {
        let db = state.system_db.lock().expect("system db");
        db.query_row(
            "SELECT require_auth, registration, verify_policy              FROM project_auth_settings WHERE project = ?1",
            [project],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .ok()
        .flatten()
    };
    match stored {
        Some((require_auth, registration, verify_policy)) => AuthPolicy {
            require_auth: Some(require_auth != 0),
            registration,
            verify_policy,
        },
        None => AuthPolicy {
            require_auth: None,
            registration: "open".to_string(),
            verify_policy: "optional".to_string(),
        },
    }
}

/// Effective user-auth gate for a project.
pub(crate) fn require_auth(state: &AppState, project: &str) -> bool {
    if let Some(v) = policy(state, project).require_auth {
        return v;
    }
    state
        .manifests()
        .into_iter()
        .find(|m| m.id == project)
        .map(|m| m.require_auth)
        .unwrap_or(false)
}

fn upsert_policy(
    state: &AppState,
    project: &str,
    require_auth: Option<bool>,
    registration: Option<&str>,
    verify_policy: Option<&str>,
) {
    ensure_settings_table(state);
    let current = policy(state, project);
    let db = state.system_db.lock().expect("system db");
    let _ = db.execute(
        "INSERT INTO project_auth_settings          (project, require_auth, registration, verify_policy, updated_at)          VALUES (?1, ?2, ?3, ?4, unixepoch())          ON CONFLICT(project) DO UPDATE SET require_auth = ?2,            registration = ?3, verify_policy = ?4, updated_at = unixepoch()",
        rusqlite::params![
            project,
            require_auth
                .or(current.require_auth)
                .unwrap_or(false) as i64,
            registration.unwrap_or(&current.registration),
            verify_policy.unwrap_or(&current.verify_policy),
        ],
    );
}

/// SMTP configured? Verification/reset mail and the `required`
/// policy depend on it; without it the Console is the fallback.
pub(crate) fn mail_configured(state: &AppState) -> bool {
    crate::messaging::load_smtp_config(&state.data_dir).is_some()
}

// ---------------------------------------------------------------------------
// Users + sessions (per-project DB)
// ---------------------------------------------------------------------------

fn user_from_row(row: &rusqlite::Row) -> rusqlite::Result<UserInfo> {
    Ok(UserInfo {
        id: row.get(0)?,
        email: row.get(1)?,
        role: row.get(2)?,
        disabled: row.get::<_, i64>(3)? != 0,
        created_at: row.get(4)?,
        email_verified: row.get::<_, i64>(5)? != 0,
    })
}

const USER_COLS: &str = "id, email, role, disabled, created_at, (email_verified_at IS NOT NULL)";

/// Create a user. `role: None` means "default": admin for the
/// project's first user, member afterwards. An explicit role is
/// honored except that the first user is always admin (a project
/// must never start with nobody able to administer it).
pub(crate) fn create_user(
    state: &AppState,
    project: &str,
    email_raw: &str,
    password: &str,
    role: Option<&str>,
    mark_verified: bool,
) -> ApiResult<UserInfo> {
    if !valid_project_id(project) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
    }
    let email =
        normalize_email(email_raw).ok_or_else(|| err(StatusCode::BAD_REQUEST, "邮箱格式不正确"))?;
    validate_password(password).map_err(|(s, m)| err(s, &m))?;
    if let Some(r) = role {
        if !valid_role(r) {
            return Err(err(StatusCode::BAD_REQUEST, "role 只能是 admin 或 member"));
        }
    }
    // Hash before taking the DB lock (argon2 is deliberately slow).
    let phc = hash_password(password).map_err(|e| {
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("密码哈希失败：{e}"),
        )
    })?;
    let id = format!("usr_{}", random_hex(8));
    db(state, project, |conn| {
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let role = if count == 0 {
            "admin"
        } else {
            role.unwrap_or("member")
        };
        // First user (bootstrap admin) and Console-created users
        // are born verified: nobody else could verify them.
        let verified_at: Option<i64> = if mark_verified || count == 0 {
            Some(now_secs())
        } else {
            None
        };
        conn.execute(
            "INSERT INTO users (id, email, password_hash, role, email_verified_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![id, email, phc, role, verified_at],
        )
        .map_err(|e| {
            if e.to_string().contains("UNIQUE") {
                // Deliberately vague: registration must not become
                // an account-existence oracle beyond the minimum.
                (
                    StatusCode::CONFLICT,
                    "注册失败：该邮箱可能已被使用".to_string(),
                )
            } else {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
        })?;
        conn.query_row(
            &format!("SELECT {USER_COLS} FROM users WHERE id = ?1"),
            [&id],
            user_from_row,
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })
    .inspect(|user| {
        crate::messaging::emit_event(
            state,
            project,
            "user.created",
            serde_json::json!({
                "id": user.id, "email": user.email, "role": user.role,
            }),
        );
    })
}

pub(crate) fn create_session(
    state: &AppState,
    project: &str,
    user_id: &str,
) -> ApiResult<(String, i64)> {
    let token = format!("jm_sess_{}", random_hex(32));
    let expires = now_secs() + SESSION_TTL_SECS;
    let hash = sha256_hex(token.as_bytes());
    db(state, project, |conn| {
        let _ = conn.execute(
            "DELETE FROM user_sessions WHERE expires_at <= ?1",
            [now_secs()],
        );
        conn.execute(
            "INSERT INTO user_sessions (id_hash, user_id, expires_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![hash, user_id, expires],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(())
    })?;
    Ok((token, expires))
}

fn revoke_session(state: &AppState, project: &str, token: &str) {
    let _ = db(state, project, |conn| {
        conn.execute(
            "DELETE FROM user_sessions WHERE id_hash = ?1",
            [sha256_hex(token.as_bytes())],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(())
    });
}

fn revoke_all_sessions(conn: &rusqlite::Connection, user_id: &str) {
    let _ = conn.execute("DELETE FROM user_sessions WHERE user_id = ?1", [user_id]);
}

/// Session token presented by the caller: `X-JM-User-Session`
/// header (SDK / non-browser) or the per-project HttpOnly cookie.
pub(crate) fn session_token_from(headers: &HeaderMap, project: &str) -> Option<String> {
    if let Some(v) = headers
        .get("x-jm-user-session")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        return Some(v.to_string());
    }
    let cookie_name = format!("jm_user_{project}");
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';').find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        (k == cookie_name).then(|| v.to_string())
    })
}

/// The logged-in user for this project, if a valid (unexpired,
/// not disabled) session was presented.
pub(crate) fn session_user(
    state: &AppState,
    project: &str,
    headers: &HeaderMap,
) -> Option<UserInfo> {
    if !valid_project_id(project) {
        return None;
    }
    let token = session_token_from(headers, project)?;
    db(state, project, |conn| {
        conn.query_row(
            "SELECT u.id, u.email, u.role, u.disabled, u.created_at, (u.email_verified_at IS NOT NULL) FROM users u
             JOIN user_sessions s ON s.user_id = u.id
             WHERE s.id_hash = ?1 AND s.expires_at > ?2 AND u.disabled = 0",
            rusqlite::params![sha256_hex(token.as_bytes()), now_secs()],
            |row| {
                Ok(UserInfo {
                    id: row.get(0)?,
                    email: row.get(1)?,
                    role: row.get(2)?,
                    disabled: row.get::<_, i64>(3)? != 0,
                    created_at: row.get(4)?,
                    email_verified: row.get::<_, i64>(5)? != 0,
                })
            },
        )
        .optional()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })
    .ok()
    .flatten()
}

/// The require_auth gate shared by data/fn/ai auth middleware.
/// Returns the session user (for `base.user` in functions) or a
/// 401 with code `auth_required` the app reacts to by showing
/// its login gate. Callers skip this for the master token.
pub(crate) fn enforce_user(
    state: &AppState,
    project: &str,
    headers: &HeaderMap,
) -> Result<Option<UserInfo>, (StatusCode, Json<ApiError>)> {
    let user = session_user(state, project, headers);
    if require_auth(state, project) && user.is_none() {
        return Err(err_code(
            StatusCode::UNAUTHORIZED,
            "该项目已开启用户认证，请先登录",
            "auth_required",
        ));
    }
    Ok(user)
}

pub(crate) fn session_cookie_header(
    state: &AppState,
    project: &str,
    value: &str,
    max_age: i64,
    headers: &HeaderMap,
) -> String {
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("https"))
        .unwrap_or(false)
        || state
            .auth
            .public_url
            .as_deref()
            .map(|u| u.starts_with("https://"))
            .unwrap_or(false);
    // Path=/api so the cookie reaches data/fn/ai routes but is
    // not sprayed at static app assets; the per-project name
    // keeps single-domain deployments from clobbering each other.
    format!(
        "jm_user_{project}={value}; HttpOnly; SameSite=Strict; Path=/api; Max-Age={max_age}{}",
        if secure { "; Secure" } else { "" }
    )
}

fn auth_success_response(
    state: &AppState,
    project: &str,
    headers: &HeaderMap,
    status: StatusCode,
    user: &UserInfo,
    session_token: &str,
    expires_at: i64,
) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::SET_COOKIE,
            session_cookie_header(state, project, session_token, SESSION_TTL_SECS, headers),
        )
        .body(Body::from(
            json!({
                "user": user.to_json(),
                "project": project,
                // Also returned for SDK/non-browser clients, which
                // send it back as X-JM-User-Session. Browser apps
                // should rely on the HttpOnly cookie and not
                // persist this value.
                "session_token": session_token,
                "expires_at": expires_at,
            })
            .to_string(),
        ))
        .expect("response")
}

// ---------------------------------------------------------------------------
// Email verification + password reset tokens, invites
// ---------------------------------------------------------------------------

const VERIFY_TTL_SECS: i64 = 24 * 3600;
const RESET_TTL_SECS: i64 = 3600;

/// Issue a single-use token for `purpose` ("verify" | "reset").
/// Only the hash is stored; earlier unused tokens for the same
/// purpose are invalidated so only the newest link works.
fn issue_token(state: &AppState, project: &str, user_id: &str, purpose: &str) -> ApiResult<String> {
    let prefix = if purpose == "verify" {
        "jm_vrf_"
    } else {
        "jm_rst_"
    };
    let token = format!("{prefix}{}", random_hex(32));
    let ttl = if purpose == "verify" {
        VERIFY_TTL_SECS
    } else {
        RESET_TTL_SECS
    };
    let hash = sha256_hex(token.as_bytes());
    db(state, project, |conn| {
        let _ = conn.execute(
            "DELETE FROM auth_tokens WHERE expires_at <= ?1 OR used_at IS NOT NULL",
            [now_secs()],
        );
        conn.execute(
            "UPDATE auth_tokens SET used_at = ?1 \
             WHERE user_id = ?2 AND purpose = ?3 AND used_at IS NULL",
            rusqlite::params![now_secs(), user_id, purpose],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        conn.execute(
            "INSERT INTO auth_tokens (id_hash, user_id, purpose, expires_at) \
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![hash, user_id, purpose, now_secs() + ttl],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(())
    })?;
    Ok(token)
}

/// Consume a token: returns the user id iff it exists, matches
/// the purpose, is unused and unexpired. Consumption is atomic
/// (conditional UPDATE), so a token can never be replayed.
fn consume_token(
    state: &AppState,
    project: &str,
    token: &str,
    purpose: &str,
) -> ApiResult<Option<String>> {
    if !valid_project_id(project) || token.is_empty() || token.len() > 200 {
        return Ok(None);
    }
    let hash = sha256_hex(token.as_bytes());
    db(state, project, |conn| {
        let user_id: Option<String> = conn
            .query_row(
                "SELECT user_id FROM auth_tokens \
                 WHERE id_hash = ?1 AND purpose = ?2 AND used_at IS NULL \
                   AND expires_at > ?3",
                rusqlite::params![hash, purpose, now_secs()],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let Some(user_id) = user_id else {
            return Ok(None);
        };
        let changed = conn
            .execute(
                "UPDATE auth_tokens SET used_at = ?1 \
                 WHERE id_hash = ?2 AND used_at IS NULL AND expires_at > ?1",
                rusqlite::params![now_secs(), hash],
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(if changed == 1 { Some(user_id) } else { None })
    })
}

pub(crate) fn user_count(state: &AppState, project: &str) -> i64 {
    db(state, project, |conn| {
        conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })
    .unwrap_or(0)
}

pub(crate) fn find_user_by_email(state: &AppState, project: &str, email: &str) -> Option<UserInfo> {
    db(state, project, |conn| {
        conn.query_row(
            &format!("SELECT {USER_COLS} FROM users WHERE email = ?1"),
            [email],
            user_from_row,
        )
        .optional()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })
    .ok()
    .flatten()
}

/// Public base URL for links in mail: configured public URL wins,
/// else the request's own scheme+host (app origin / single
/// domain), so links work in both deployment shapes.
pub(crate) fn link_base(state: &AppState, headers: &HeaderMap) -> String {
    if let Some(u) = &state.auth.public_url {
        return u.trim_end_matches('/').to_string();
    }
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|v| matches!(*v, "http" | "https"))
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1:8787");
    format!("{scheme}://{host}")
}

/// Send a verification / reset mail through the SMTP pipeline.
/// Returns Ok(true) sent, Ok(false) SMTP not configured (caller
/// degrades explicitly), Err(message) send failure.
async fn send_auth_mail(
    state: &AppState,
    project: &str,
    headers: &HeaderMap,
    user: &UserInfo,
    purpose: &str,
) -> Result<bool, String> {
    if !mail_configured(state) {
        return Ok(false);
    }
    let token =
        issue_token(state, project, &user.id, purpose).map_err(|(_, e)| e.0.error.clone())?;
    let base = link_base(state, headers);
    let (subject, text) = if purpose == "verify" {
        (
            format!("验证你的邮箱（{project}）"),
            format!(
                "你好，\n\n请点击下面的链接验证邮箱，链接 24 小时内有效且只能使用一次：\n\n\
                 {base}/auth/verify?project={project}&token={token}\n\n\
                 如果这不是你本人的操作，请忽略这封邮件。"
            ),
        )
    } else {
        (
            format!("重置你的密码（{project}）"),
            format!(
                "你好，\n\n请点击下面的链接重置密码，链接 1 小时内有效且只能使用一次；\
                 重置后所有已登录会话都会失效：\n\n\
                 {base}/auth/reset?project={project}&token={token}\n\n\
                 如果这不是你本人的操作，请忽略这封邮件，你的密码不会改变。"
            ),
        )
    };
    let mail = crate::messaging::MailRequest {
        to: vec![user.email.clone()],
        subject,
        text,
        html: String::new(),
    };
    let state2 = state.clone();
    let project2 = project.to_string();
    let result = tokio::task::spawn_blocking(move || {
        crate::messaging::send_mail_logged(&state2, &project2, &mail)
    })
    .await
    .map_err(|e| e.to_string())?;
    match result {
        Ok(_) => Ok(true),
        Err((_, msg, _)) => Err(msg),
    }
}

// ---- invite codes (stored hashed, like every other credential) ----

fn invite_code_hash(code: &str) -> String {
    sha256_hex(code.trim().as_bytes())
}

/// Validate + consume one use. Returns false for unknown /
/// revoked / expired / exhausted codes (one vague outcome).
fn consume_invite(state: &AppState, project: &str, code: &str) -> bool {
    if code.trim().is_empty() {
        return false;
    }
    db(state, project, |conn| {
        let changed = conn
            .execute(
                "UPDATE invite_codes SET uses = uses + 1 \
                 WHERE code_hash = ?1 AND revoked = 0 AND uses < max_uses \
                   AND (expires_at IS NULL OR expires_at > ?2)",
                rusqlite::params![invite_code_hash(code), now_secs()],
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(changed == 1)
    })
    .unwrap_or(false)
}

fn refund_invite(state: &AppState, project: &str, code: &str) {
    let _ = db(state, project, |conn| {
        conn.execute(
            "UPDATE invite_codes SET uses = MAX(uses - 1, 0) WHERE code_hash = ?1",
            [invite_code_hash(code)],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(())
    });
}

// ---------------------------------------------------------------------------
// Rate limiting (in-memory; restart clearing it is acceptable)
// ---------------------------------------------------------------------------

fn attempts() -> &'static Mutex<HashMap<String, Vec<i64>>> {
    static ATTEMPTS: OnceLock<Mutex<HashMap<String, Vec<i64>>>> = OnceLock::new();
    ATTEMPTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn rate_limited(key: &str, limit: usize) -> bool {
    let now = now_secs();
    let mut map = attempts().lock().expect("auth attempts");
    let entry = map.entry(key.to_string()).or_default();
    entry.retain(|t| now - t < RATE_WINDOW_SECS);
    entry.len() >= limit
}

fn record_attempt(key: &str) {
    attempts()
        .lock()
        .expect("auth attempts")
        .entry(key.to_string())
        .or_default()
        .push(now_secs());
}

fn clear_attempts(key: &str) {
    attempts().lock().expect("auth attempts").remove(key);
}

// ---------------------------------------------------------------------------
// Auth API guard: app token bound to the project, or master token
// ---------------------------------------------------------------------------

pub(crate) async fn auth_api_guard(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if !state.auth.enabled {
        return next.run(req).await;
    }
    let segments: Vec<&str> = req
        .uri()
        .path()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let project = match segments.as_slice() {
        ["api", "projects", project, "auth", ..] => *project,
        _ => return err(StatusCode::NOT_FOUND, "not found").into_response(),
    };
    // Email-link endpoints: the single-use token in the body is
    // the credential, and the user clicking from their mailbox
    // has no app token. Everything else keeps the app-token gate.
    if matches!(
        segments.as_slice(),
        ["api", "projects", _, "auth", "verify"]
            | ["api", "projects", _, "auth", "password-reset", "confirm"]
            // OAuth start/callback are browser navigations (no app
            // token possible); state+PKCE+cookie protect the flow.
            | ["api", "projects", _, "auth", "oauth", _, "start"]
            | ["api", "projects", _, "auth", "oauth", _, "callback"]
    ) {
        return next.run(req).await;
    }
    let Some(token) = request_token(&req) else {
        return err(StatusCode::UNAUTHORIZED, "missing capability token").into_response();
    };
    match authenticate(&state, &token) {
        Caller::Master => next.run(req).await,
        Caller::App(m) if m.id == project => next.run(req).await,
        Caller::App(_) => err(
            StatusCode::FORBIDDEN,
            "app token may only access its own project",
        )
        .into_response(),
        Caller::Invalid => err(StatusCode::UNAUTHORIZED, "invalid token").into_response(),
    }
}

// ---------------------------------------------------------------------------
// Auth endpoints: /api/projects/{project}/auth/*
// ---------------------------------------------------------------------------

fn body_str(req: &Value, key: &str) -> String {
    req.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

/// `GET .../auth/config` — lets an app decide up front whether
/// to show a login gate.
pub(crate) async fn auth_config(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    if !valid_project_id(&project) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
    }
    let pol = policy(&state, &project);
    Ok(Json(json!({
        "project": project,
        "require_auth": require_auth(&state, &project),
        "registration": pol.registration,
        "registration_open": pol.registration == "open",
        "verify_policy": pol.verify_policy,
        "mail_configured": mail_configured(&state),
        // Only enabled+configured providers; empty = no OAuth entry.
        "oauth_providers": crate::oauth::public_providers(&state, &project),
    })))
}

/// `POST .../auth/register` {email, password} — creates the
/// account (first user becomes admin) and logs in immediately.
pub(crate) async fn register(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Response> {
    if !valid_project_id(&project) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
    }
    let ip_key = format!("register|{}|{}", project, addr.ip());
    if rate_limited(&ip_key, REGISTER_LIMIT) {
        return Err(err(
            StatusCode::TOO_MANY_REQUESTS,
            "注册尝试过于频繁，请稍后再试",
        ));
    }
    record_attempt(&ip_key);
    // Registration policy. Bootstrap exception: a project with
    // zero users always accepts its first (admin) registration,
    // whatever the policy says — otherwise closed/invite could
    // brick a fresh deployment.
    let pol = policy(&state, &project);
    let bootstrap = user_count(&state, &project) == 0;
    let invite_code = body_str(&req, "invite_code");
    let mut invite_consumed = false;
    if !bootstrap {
        match pol.registration.as_str() {
            "closed" => {
                return Err(err_code(
                    StatusCode::FORBIDDEN,
                    "该项目已关闭注册，请联系管理员创建账号",
                    "registration_closed",
                ));
            }
            "invite" => {
                if !consume_invite(&state, &project, &invite_code) {
                    return Err(err_code(
                        StatusCode::FORBIDDEN,
                        "邀请码无效、已用完或已过期",
                        "invite_invalid",
                    ));
                }
                invite_consumed = true;
            }
            _ => {}
        }
    }
    let email = body_str(&req, "email");
    let user = match create_user(
        &state,
        &project,
        &email,
        &body_str(&req, "password"),
        None,
        false,
    ) {
        Ok(u) => u,
        Err(e) => {
            if invite_consumed {
                refund_invite(&state, &project, &invite_code);
            }
            crate::logs::emit(
                &state,
                "warn",
                "auth",
                Some(&project),
                "用户注册失败",
                serde_json::json!({ "email": email, "ip": addr.ip().to_string() }),
            );
            return Err(e);
        }
    };
    crate::logs::emit(
        &state,
        "info",
        "auth",
        Some(&project),
        "用户注册成功",
        serde_json::json!({ "email": user.email, "role": user.role, "ip": addr.ip().to_string() }),
    );
    // Email verification. `required` only blocks login when SMTP
    // can actually deliver the link; without SMTP it degrades to
    // optional and says so (Console manual verify is the path).
    let mail_ok = mail_configured(&state);
    let mut verification_sent = false;
    if pol.verify_policy != "off" && !user.email_verified {
        match send_auth_mail(&state, &project, &headers, &user, "verify").await {
            Ok(sent) => verification_sent = sent,
            Err(msg) => {
                crate::logs::emit(
                    &state,
                    "error",
                    "auth",
                    Some(&project),
                    format!("验证邮件发送失败：{msg}"),
                    serde_json::json!({ "email": user.email }),
                );
            }
        }
    }
    if pol.verify_policy == "required" && mail_ok && !user.email_verified {
        return Ok(Response::builder()
            .status(StatusCode::CREATED)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "user": user.to_json(),
                    "project": project,
                    "email_verification_required": true,
                    "verification_sent": verification_sent,
                    "note": "注册成功，请点击验证邮件中的链接完成验证后再登录",
                })
                .to_string(),
            ))
            .expect("response"));
    }
    let (token, expires) = create_session(&state, &project, &user.id)?;
    Ok(auth_success_response(
        &state,
        &project,
        &headers,
        StatusCode::CREATED,
        &user,
        &token,
        expires,
    ))
}

/// `POST .../auth/login` {email, password}. Unknown email, wrong
/// password and disabled account all return the same error, and
/// the unknown-email path still pays an argon2 verification.
pub(crate) async fn login(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Response> {
    if !valid_project_id(&project) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
    }
    let email = normalize_email(&body_str(&req, "email")).unwrap_or_default();
    let password = body_str(&req, "password");
    let fail_key = format!("login|{project}|{email}|{}", addr.ip());
    if rate_limited(&fail_key, LOGIN_FAIL_LIMIT) {
        crate::logs::emit(
            &state,
            "warn",
            "auth",
            Some(&project),
            "用户登录被限速",
            serde_json::json!({ "email": email, "ip": addr.ip().to_string() }),
        );
        return Err(err(
            StatusCode::TOO_MANY_REQUESTS,
            "登录失败次数过多，请 5 分钟后再试",
        ));
    }
    let found = db(&state, &project, |conn| {
        conn.query_row(
            &format!("SELECT {USER_COLS}, password_hash FROM users WHERE email = ?1"),
            [&email],
            |row| {
                Ok((
                    UserInfo {
                        id: row.get(0)?,
                        email: row.get(1)?,
                        role: row.get(2)?,
                        disabled: row.get::<_, i64>(3)? != 0,
                        created_at: row.get(4)?,
                        email_verified: row.get::<_, i64>(5)? != 0,
                    },
                    row.get::<_, String>(6)?,
                ))
            },
        )
        .optional()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })?;
    let (user, phc) = match found {
        Some(pair) => pair,
        None => {
            let _ = verify_password(&password, dummy_hash());
            record_attempt(&fail_key);
            crate::logs::emit(
                &state,
                "warn",
                "auth",
                Some(&project),
                "用户登录失败",
                serde_json::json!({ "email": email, "ip": addr.ip().to_string() }),
            );
            return Err(err(StatusCode::UNAUTHORIZED, "邮箱或密码不正确"));
        }
    };
    if user.disabled || !verify_password(&password, &phc) {
        record_attempt(&fail_key);
        crate::logs::emit(
            &state,
            "warn",
            "auth",
            Some(&project),
            "用户登录失败",
            serde_json::json!({ "email": email, "ip": addr.ip().to_string(), "disabled": user.disabled }),
        );
        return Err(err(StatusCode::UNAUTHORIZED, "邮箱或密码不正确"));
    }
    // Verification policy `required`: correct password is not
    // enough until the mailbox is proven — but only when SMTP
    // can deliver the link (explicit degradation otherwise).
    if policy(&state, &project).verify_policy == "required"
        && mail_configured(&state)
        && !user.email_verified
    {
        crate::logs::emit(
            &state,
            "warn",
            "auth",
            Some(&project),
            "未验证邮箱用户登录被拒（verify_policy=required）",
            serde_json::json!({ "email": user.email, "ip": addr.ip().to_string() }),
        );
        return Err(err_code(
            StatusCode::FORBIDDEN,
            "邮箱尚未验证，请点击验证邮件中的链接，或重新发送验证邮件",
            "email_unverified",
        ));
    }
    clear_attempts(&fail_key);
    crate::logs::emit(
        &state,
        "info",
        "auth",
        Some(&project),
        "用户登录成功",
        serde_json::json!({ "email": user.email, "role": user.role, "ip": addr.ip().to_string() }),
    );
    let (token, expires) = create_session(&state, &project, &user.id)?;
    Ok(auth_success_response(
        &state,
        &project,
        &headers,
        StatusCode::OK,
        &user,
        &token,
        expires,
    ))
}

/// `POST .../auth/logout` — revoke the presented session.
pub(crate) async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(project): Path<String>,
) -> Response {
    if let Some(token) = session_token_from(&headers, &project) {
        revoke_session(&state, &project, &token);
        crate::logs::emit(
            &state,
            "info",
            "auth",
            Some(&project),
            "用户退出登录",
            serde_json::json!({}),
        );
    }
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::SET_COOKIE,
            session_cookie_header(&state, &project, "", 0, &headers),
        )
        .body(Body::from(json!({ "ok": true }).to_string()))
        .expect("response")
}

/// `GET .../auth/me` — current user or 401 auth_required.
pub(crate) async fn me(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    match session_user(&state, &project, &headers) {
        Some(user) => Ok(Json(json!({
            "user": user.to_json(),
            "project": project,
            "require_auth": require_auth(&state, &project),
        }))),
        None => Err(err_code(
            StatusCode::UNAUTHORIZED,
            "未登录或会话已过期",
            "auth_required",
        )),
    }
}

/// `POST .../auth/password` {current_password, new_password}.
/// Revokes every session (including the current one): the user
/// logs in again with the new password everywhere.
pub(crate) async fn change_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Response> {
    let Some(user) = session_user(&state, &project, &headers) else {
        return Err(err_code(
            StatusCode::UNAUTHORIZED,
            "未登录或会话已过期",
            "auth_required",
        ));
    };
    let current = body_str(&req, "current_password");
    let new_password = body_str(&req, "new_password");
    validate_password(&new_password).map_err(|(s, m)| err(s, &m))?;
    let phc = db(&state, &project, |conn| {
        conn.query_row(
            "SELECT password_hash FROM users WHERE id = ?1",
            [&user.id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })?
    .unwrap_or_default();
    if !verify_password(&current, &phc) {
        crate::logs::emit(
            &state,
            "warn",
            "auth",
            Some(&project),
            "用户改密失败（当前密码不正确）",
            serde_json::json!({ "email": user.email }),
        );
        return Err(err(StatusCode::UNAUTHORIZED, "当前密码不正确"));
    }
    let new_phc = hash_password(&new_password).map_err(|e| {
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("密码哈希失败：{e}"),
        )
    })?;
    db(&state, &project, |conn| {
        conn.execute(
            "UPDATE users SET password_hash = ?1, updated_at = unixepoch() WHERE id = ?2",
            rusqlite::params![new_phc, user.id],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        revoke_all_sessions(conn, &user.id);
        Ok(())
    })?;
    crate::logs::emit(
        &state,
        "info",
        "auth",
        Some(&project),
        "用户修改密码（全部会话已失效）",
        serde_json::json!({ "email": user.email }),
    );
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::SET_COOKIE,
            session_cookie_header(&state, &project, "", 0, &headers),
        )
        .body(Body::from(
            json!({ "ok": true, "note": "密码已修改，所有会话已失效，请重新登录" }).to_string(),
        ))
        .expect("response"))
}

// ---------------------------------------------------------------------------
// Email verification + password reset endpoints
// ---------------------------------------------------------------------------

const UNIFORM_MAIL_NOTE: &str = "如果该邮箱已注册，邮件已发送，请查收（包括垃圾箱）";

/// `POST .../auth/verify` {token} — consume a verification
/// token (public: the token is the credential, see guard).
pub(crate) async fn verify_email(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    let token = body_str(&req, "token");
    let Some(user_id) = consume_token(&state, &project, &token, "verify")? else {
        return Err(err_code(
            StatusCode::BAD_REQUEST,
            "验证链接无效、已过期或已被使用，请重新发送验证邮件",
            "token_invalid",
        ));
    };
    db(&state, &project, |conn| {
        conn.execute(
            "UPDATE users SET email_verified_at = COALESCE(email_verified_at, ?1), \
             updated_at = unixepoch() WHERE id = ?2",
            rusqlite::params![now_secs(), user_id],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(())
    })?;
    crate::logs::emit(
        &state,
        "info",
        "auth",
        Some(&project),
        "用户邮箱验证成功",
        serde_json::json!({ "user_id": user_id }),
    );
    Ok(Json(json!({ "ok": true, "email_verified": true })))
}

/// `POST .../auth/resend-verification` {email} — uniform
/// response whether or not the account exists / is verified.
pub(crate) async fn resend_verification(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    if !valid_project_id(&project) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
    }
    let email = normalize_email(&body_str(&req, "email")).unwrap_or_default();
    let key = format!("resend|{project}|{email}|{}", addr.ip());
    if rate_limited(&key, 5) {
        return Err(err(
            StatusCode::TOO_MANY_REQUESTS,
            "发送过于频繁，请 5 分钟后再试",
        ));
    }
    record_attempt(&key);
    let mail_ok = mail_configured(&state);
    if mail_ok {
        if let Some(user) = find_user_by_email(&state, &project, &email) {
            if !user.disabled && !user.email_verified {
                let _ = send_auth_mail(&state, &project, &headers, &user, "verify").await;
            }
        }
    }
    Ok(Json(json!({
        "ok": true,
        "mail_configured": mail_ok,
        "note": if mail_ok { UNIFORM_MAIL_NOTE } else {
            "邮件服务未配置，无法发送验证邮件，请联系管理员在 Console 手动验证"
        },
    })))
}

/// `POST .../auth/password-reset/request` {email} — uniform
/// response (no account enumeration), rate-limited.
pub(crate) async fn password_reset_request(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    if !valid_project_id(&project) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
    }
    let email = normalize_email(&body_str(&req, "email")).unwrap_or_default();
    let key = format!("reset|{project}|{email}|{}", addr.ip());
    if rate_limited(&key, 5) {
        return Err(err(
            StatusCode::TOO_MANY_REQUESTS,
            "发送过于频繁，请 5 分钟后再试",
        ));
    }
    record_attempt(&key);
    let mail_ok = mail_configured(&state);
    if mail_ok {
        if let Some(user) = find_user_by_email(&state, &project, &email) {
            if !user.disabled {
                let _ = send_auth_mail(&state, &project, &headers, &user, "reset").await;
            }
        }
    }
    crate::logs::emit(
        &state,
        "info",
        "auth",
        Some(&project),
        "收到密码重置请求（统一响应）",
        serde_json::json!({ "email": email, "ip": addr.ip().to_string(), "mail_configured": mail_ok }),
    );
    Ok(Json(json!({
        "ok": true,
        "mail_configured": mail_ok,
        "note": if mail_ok { UNIFORM_MAIL_NOTE } else {
            "邮件服务未配置，无法发送重置邮件，请联系管理员在 Console 重置密码"
        },
    })))
}

/// `POST .../auth/password-reset/confirm` {token, new_password}
/// — consume the reset token, set the password, revoke every
/// session. Proving mailbox control also verifies the email.
pub(crate) async fn password_reset_confirm(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    let new_password = body_str(&req, "new_password");
    validate_password(&new_password).map_err(|(s, m)| err(s, &m))?;
    let token = body_str(&req, "token");
    let Some(user_id) = consume_token(&state, &project, &token, "reset")? else {
        return Err(err_code(
            StatusCode::BAD_REQUEST,
            "重置链接无效、已过期或已被使用，请重新申请",
            "token_invalid",
        ));
    };
    let phc = hash_password(&new_password).map_err(|e| {
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("密码哈希失败：{e}"),
        )
    })?;
    db(&state, &project, |conn| {
        conn.execute(
            "UPDATE users SET password_hash = ?1, \
             email_verified_at = COALESCE(email_verified_at, ?2), \
             updated_at = unixepoch() WHERE id = ?3",
            rusqlite::params![phc, now_secs(), user_id],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        revoke_all_sessions(conn, &user_id);
        Ok(())
    })?;
    crate::logs::emit(
        &state,
        "info",
        "auth",
        Some(&project),
        "用户经邮件重置密码（全部会话已失效）",
        serde_json::json!({ "user_id": user_id }),
    );
    Ok(Json(json!({
        "ok": true,
        "note": "密码已重置，所有会话已失效，请用新密码登录",
    })))
}

/// Landing page for verification links: `/auth/verify?project=&token=`.
/// Served by the daemon itself so links work in both deployment
/// shapes; the page POSTs the token to the API.
pub(crate) async fn verify_page() -> Response {
    auth_landing_page("verify")
}

/// Landing page for reset links: `/auth/reset?project=&token=`.
pub(crate) async fn reset_page() -> Response {
    auth_landing_page("reset")
}

fn auth_landing_page(kind: &str) -> Response {
    let (title, body) = if kind == "verify" {
        (
            "验证邮箱",
            r#"<p>点击按钮完成邮箱验证。</p>
<button id="go">验证邮箱</button>"#,
        )
    } else {
        (
            "重置密码",
            r#"<p>输入新密码（至少 8 位）。重置后所有已登录会话都会失效。</p>
<input id="pw" type="password" placeholder="新密码" autocomplete="new-password">
<button id="go">重置密码</button>"#,
        )
    };
    let html = format!(
        r#"<!DOCTYPE html><html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title} · jmspace</title>
<style>body{{font-family:-apple-system,"PingFang SC","Microsoft YaHei",sans-serif;
background:#f5f6f8;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0}}
.card{{background:#fff;border-radius:16px;padding:28px;width:min(380px,90vw);
box-shadow:0 8px 32px rgba(0,0,0,.12)}}h1{{font-size:18px;margin:0 0 8px}}
p{{font-size:13px;color:#5f6368;line-height:1.6}}
input{{width:100%;box-sizing:border-box;padding:10px 12px;border:1px solid #dadce0;
border-radius:10px;font-size:14px;margin:8px 0 14px}}
button{{width:100%;padding:11px;border:0;border-radius:10px;background:#1a73e8;
color:#fff;font-size:14px;cursor:pointer}}button:disabled{{opacity:.6}}
#msg{{display:none;border-radius:10px;padding:10px 12px;font-size:13px;margin-top:12px}}
.ok{{background:#e6f4ea;color:#137333}}.err{{background:#fce8e6;color:#a50e0e}}</style>
</head><body><div class="card"><h1>{title}</h1>{body}
<div id="msg"></div></div>
<script>
var q = new URLSearchParams(location.search);
var project = q.get('project') || '', token = q.get('token') || '';
var msg = document.getElementById('msg'), go = document.getElementById('go');
function show(text, ok) {{ msg.textContent = text; msg.className = ok ? 'ok' : 'err';
  msg.style.display = 'block'; }}
go.onclick = async function () {{
  go.disabled = true;
  var path = '/api/projects/' + encodeURIComponent(project) + '/auth/' +
    ('{kind}' === 'verify' ? 'verify' : 'password-reset/confirm');
  var payload = {{ token: token }};
  if ('{kind}' === 'reset') payload.new_password = document.getElementById('pw').value;
  try {{
    var res = await fetch(path, {{ method: 'POST',
      headers: {{ 'Content-Type': 'application/json' }},
      body: JSON.stringify(payload) }});
    var data = await res.json().catch(function () {{ return {{}}; }});
    if (!res.ok) throw new Error(data.error || ('请求失败 (' + res.status + ')'));
    show(data.note || '完成，现在可以回到应用登录了。', true);
  }} catch (e) {{ show(e.message, false); go.disabled = false; }}
}};
</script></body></html>"#
    );
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(html))
        .expect("response")
}

// ---------------------------------------------------------------------------
// Console user management: /api/console/projects/{project}/users*
// (behind console session + CSRF, see console.rs)
// ---------------------------------------------------------------------------

fn check_project(project: &str) -> ApiResult<()> {
    if valid_project_id(project) {
        Ok(())
    } else {
        Err(err(StatusCode::BAD_REQUEST, "invalid project id"))
    }
}

pub(crate) async fn console_users(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let users = db(&state, &project, |conn| {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {USER_COLS},
                        (SELECT COUNT(*) FROM user_sessions s
                          WHERE s.user_id = users.id AND s.expires_at > unixepoch())
                 FROM users ORDER BY created_at, email"
            ))
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                let mut u = user_from_row(row)?.to_json();
                u["active_sessions"] = json!(row.get::<_, i64>(6)?);
                Ok(u)
            })
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })?;
    let pol = policy(&state, &project);
    Ok(Json(json!({
        "project": project,
        "require_auth": require_auth(&state, &project),
        "registration": pol.registration,
        "verify_policy": pol.verify_policy,
        "mail_configured": mail_configured(&state),
        "users": users,
        "invites": invites_json(&state, &project),
    })))
}

/// `POST .../users` {email, password, role?} — Console-created
/// account. First user of the project becomes admin regardless.
pub(crate) async fn console_create_user(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let role = req.get("role").and_then(|v| v.as_str());
    // Console-created accounts are born verified (admin vouches).
    let user = create_user(
        &state,
        &project,
        &body_str(&req, "email"),
        &body_str(&req, "password"),
        role,
        true,
    )?;
    Ok(Json(json!({ "user": user.to_json() })))
}

/// `PATCH .../users/{id}` {role?, disabled?}. Disabling revokes
/// the user's sessions immediately.
pub(crate) async fn console_update_user(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let role = req.get("role").and_then(|v| v.as_str()).map(str::to_string);
    if let Some(r) = &role {
        if !valid_role(r) {
            return Err(err(StatusCode::BAD_REQUEST, "role 只能是 admin 或 member"));
        }
    }
    let disabled = req.get("disabled").and_then(|v| v.as_bool());
    // Manual verify/unverify: the no-SMTP fallback path.
    let email_verified = req.get("email_verified").and_then(|v| v.as_bool());
    let user = db(&state, &project, |conn| {
        let current = conn
            .query_row(
                &format!("SELECT {USER_COLS} FROM users WHERE id = ?1"),
                [&id],
                user_from_row,
            )
            .optional()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or((StatusCode::NOT_FOUND, "用户不存在".to_string()))?;
        let new_role = role.clone().unwrap_or_else(|| current.role.clone());
        let new_disabled = disabled.unwrap_or(current.disabled);
        // Lockout guard: never demote/disable the last enabled admin.
        if current.role == "admin" && !current.disabled && (new_role != "admin" || new_disabled) {
            let admins: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM users WHERE role = 'admin' AND disabled = 0",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            if admins <= 1 {
                return Err((
                    StatusCode::CONFLICT,
                    "不能降级或禁用最后一个 admin（先提升另一个用户）".to_string(),
                ));
            }
        }
        conn.execute(
            "UPDATE users SET role = ?1, disabled = ?2, updated_at = unixepoch() WHERE id = ?3",
            rusqlite::params![new_role, new_disabled as i64, id],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if let Some(verified) = email_verified {
            conn.execute(
                "UPDATE users SET email_verified_at = ?1 WHERE id = ?2",
                rusqlite::params![if verified { Some(now_secs()) } else { None }, id],
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        if new_disabled {
            revoke_all_sessions(conn, &id);
        }
        conn.query_row(
            &format!("SELECT {USER_COLS} FROM users WHERE id = ?1"),
            [&id],
            user_from_row,
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })?;
    Ok(Json(json!({ "user": user.to_json() })))
}

/// `POST .../users/{id}/password` {password} — admin reset;
/// revokes all of the user's sessions.
pub(crate) async fn console_reset_password(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let password = body_str(&req, "password");
    validate_password(&password).map_err(|(s, m)| err(s, &m))?;
    let phc = hash_password(&password).map_err(|e| {
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("密码哈希失败：{e}"),
        )
    })?;
    db(&state, &project, |conn| {
        let changed = conn
            .execute(
                "UPDATE users SET password_hash = ?1, updated_at = unixepoch() WHERE id = ?2",
                rusqlite::params![phc, id],
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if changed == 0 {
            return Err((StatusCode::NOT_FOUND, "用户不存在".to_string()));
        }
        revoke_all_sessions(conn, &id);
        Ok(())
    })?;
    Ok(Json(json!({ "ok": true })))
}

/// `PUT .../auth-settings` {require_auth} — Console override of
/// the manifest flag, effective immediately.
pub(crate) async fn console_auth_settings(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let require = req.get("require_auth").and_then(|v| v.as_bool());
    let registration = req.get("registration").and_then(|v| v.as_str());
    if let Some(r) = registration {
        if !matches!(r, "open" | "invite" | "closed") {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "registration 只能是 open / invite / closed",
            ));
        }
    }
    let verify_policy = req.get("verify_policy").and_then(|v| v.as_str());
    if let Some(v) = verify_policy {
        if !matches!(v, "off" | "optional" | "required") {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "verify_policy 只能是 off / optional / required",
            ));
        }
    }
    if require.is_none() && registration.is_none() && verify_policy.is_none() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "至少提供 require_auth / registration / verify_policy 之一",
        ));
    }
    upsert_policy(&state, &project, require, registration, verify_policy);
    let pol = policy(&state, &project);
    Ok(Json(json!({
        "project": project,
        "require_auth": require_auth(&state, &project),
        "registration": pol.registration,
        "verify_policy": pol.verify_policy,
        "mail_configured": mail_configured(&state),
    })))
}

// ---- Console invite codes ----

fn invites_json(state: &AppState, project: &str) -> Value {
    let rows = db(state, project, |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, note, max_uses, uses, expires_at, revoked, created_at \
                 FROM invite_codes ORDER BY created_at DESC, rowid DESC LIMIT 100",
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "note": row.get::<_, String>(1)?,
                    "max_uses": row.get::<_, i64>(2)?,
                    "uses": row.get::<_, i64>(3)?,
                    "expires_at": row.get::<_, Option<i64>>(4)?,
                    "revoked": row.get::<_, i64>(5)? != 0,
                    "created_at": row.get::<_, i64>(6)?,
                }))
            })
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })
    .unwrap_or_default();
    json!(rows)
}

pub(crate) async fn console_invites(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    Ok(Json(json!({
        "project": project,
        "invites": invites_json(&state, &project),
    })))
}

/// `POST .../invites` {note?, max_uses?, expires_in_days?} —
/// the plaintext code is returned exactly once (hash stored).
pub(crate) async fn console_create_invite(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let note = body_str(&req, "note");
    let max_uses = req
        .get("max_uses")
        .and_then(|v| v.as_i64())
        .unwrap_or(1)
        .clamp(1, 10000);
    let expires_at = req
        .get("expires_in_days")
        .and_then(|v| v.as_i64())
        .filter(|d| *d > 0)
        .map(|d| now_secs() + d.min(3650) * 86400);
    let code = format!("jm-inv-{}", &random_hex(10));
    let id = format!("inv_{}", random_hex(6));
    db(&state, &project, |conn| {
        conn.execute(
            "INSERT INTO invite_codes (id, code_hash, note, max_uses, expires_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![id, invite_code_hash(&code), note, max_uses, expires_at],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(())
    })?;
    Ok(Json(json!({
        "invite": {
            "id": id,
            "code": code,
            "note": note,
            "max_uses": max_uses,
            "uses": 0,
            "expires_at": expires_at,
        },
        "note": "邀请码只显示这一次，请立即保存",
    })))
}

pub(crate) async fn console_revoke_invite(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let changed = db(&state, &project, |conn| {
        conn.execute("UPDATE invite_codes SET revoked = 1 WHERE id = ?1", [&id])
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })?;
    if changed == 0 {
        return Err(err(StatusCode::NOT_FOUND, "邀请码不存在"));
    }
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_validation() {
        assert_eq!(
            normalize_email("  Alice@Example.COM ").as_deref(),
            Some("alice@example.com")
        );
        assert_eq!(
            normalize_email("a@localhost").as_deref(),
            Some("a@localhost")
        );
        for bad in ["", "no-at", "a@b", "a b@c.com", "@x.com", "a@.com", "a@x."] {
            assert_eq!(normalize_email(bad), None, "{bad}");
        }
    }

    #[test]
    fn password_hash_roundtrip() {
        let phc = hash_password("correct horse battery").expect("hash");
        assert!(phc.starts_with("$argon2id$"), "{phc}");
        assert!(verify_password("correct horse battery", &phc));
        assert!(!verify_password("wrong password", &phc));
        assert!(!verify_password("correct horse battery", "not-a-phc"));
    }

    #[test]
    fn password_policy() {
        assert!(validate_password("1234567").is_err());
        assert!(validate_password("12345678").is_ok());
        assert!(validate_password(&"x".repeat(129)).is_err());
    }
}
