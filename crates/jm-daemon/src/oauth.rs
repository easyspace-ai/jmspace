//! OAuth2 / OIDC login (night slice 21).
//!
//! Per-project provider configuration (GitHub / Google presets
//! plus one custom OIDC issuer), managed in the Console. Client
//! secrets live only in the daemon's system.db and are never
//! echoed back to any page. Authorization-code flow with PKCE
//! (S256), a single-use server-side `state` bound to the browser
//! by an HttpOnly cookie (login-CSRF defense), and a `nonce` for
//! OIDC providers. Identity is taken from the provider's
//! userinfo endpoint over TLS with the access token; an
//! `id_token`, when present, is never trusted on its own.
//!
//! Account binding / same-email merge policy (explicit):
//! - A known (provider, subject) identity logs straight into its
//!   bound project user.
//! - Otherwise, if a project user already owns the provider
//!   email, the identity is merged into that account ONLY when
//!   the provider asserts the email is verified AND the local
//!   account's email is verified too. Any other combination is
//!   rejected with an explanation (never silently merged, never
//!   a duplicate account): an unverified provider email could
//!   belong to someone else, and merging into a locally
//!   unverified account would hand it to whoever pre-registered
//!   that address.
//! - With no existing account, a new user is created (subject to
//!   the project's registration policy; the bootstrap first user
//!   is always allowed and becomes admin), marked verified iff
//!   the provider verified the email. OAuth-only accounts get a
//!   random unusable password hash; password login stays
//!   impossible until an admin/reset sets one.
//! - No email from the provider -> rejected (email is the
//!   account key in this system).
//!
//! Unconfigured/disabled providers expose no entry point:
//! `auth/config` lists only enabled, fully configured providers.

use crate::auth::{self, UserInfo};
use crate::{AppState, err, random_hex, sha256_hex, unix_millis};
use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use jm_contracts::{ApiError, valid_project_id};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::collections::HashMap;

type ApiResult<T> = Result<T, (StatusCode, Json<ApiError>)>;

const FLOW_TTL_SECS: i64 = 600;

fn now_secs() -> i64 {
    (unix_millis() / 1000) as i64
}

// ---------------------------------------------------------------------------
// Provider configuration (system.db; secret never leaves the daemon)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct ProviderConfig {
    pub project: String,
    pub provider: String, // "github" | "google" | "custom"
    pub display_name: String,
    pub issuer: String,
    pub authorize_url: String,
    pub token_url: String,
    pub userinfo_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub scopes: String,
    pub enabled: bool,
}

impl ProviderConfig {
    fn configured(&self) -> bool {
        self.enabled && !self.client_id.is_empty() && !self.client_secret.is_empty()
    }
    fn label(&self) -> String {
        if !self.display_name.is_empty() {
            self.display_name.clone()
        } else {
            match self.provider.as_str() {
                "github" => "GitHub".to_string(),
                "google" => "Google".to_string(),
                _ => "OAuth".to_string(),
            }
        }
    }
    fn default_scopes(&self) -> &'static str {
        match self.provider.as_str() {
            "github" => "read:user user:email",
            _ => "openid email profile",
        }
    }
    fn scopes(&self) -> String {
        if self.scopes.trim().is_empty() {
            self.default_scopes().to_string()
        } else {
            self.scopes.clone()
        }
    }
    /// Public view: no secret, only whether one is stored.
    fn to_json(&self) -> Value {
        json!({
            "provider": self.provider,
            "label": self.label(),
            "display_name": self.display_name,
            "issuer": self.issuer,
            "authorize_url": self.authorize_url,
            "token_url": self.token_url,
            "userinfo_url": self.userinfo_url,
            "client_id": self.client_id,
            "has_client_secret": !self.client_secret.is_empty(),
            "scopes": self.scopes,
            "enabled": self.enabled,
            "configured": self.configured(),
            "callback_path": format!(
                "/api/projects/{}/auth/oauth/{}/callback", self.project, self.provider),
        })
    }
}

fn ensure_tables(state: &AppState) {
    let db = state.system_db.lock().expect("system db");
    let _ = db.execute_batch(
        "CREATE TABLE IF NOT EXISTS oauth_providers (
            project TEXT NOT NULL,
            provider TEXT NOT NULL,
            display_name TEXT NOT NULL DEFAULT '',
            issuer TEXT NOT NULL DEFAULT '',
            authorize_url TEXT NOT NULL DEFAULT '',
            token_url TEXT NOT NULL DEFAULT '',
            userinfo_url TEXT NOT NULL DEFAULT '',
            client_id TEXT NOT NULL DEFAULT '',
            client_secret TEXT NOT NULL DEFAULT '',
            scopes TEXT NOT NULL DEFAULT '',
            enabled INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
            PRIMARY KEY (project, provider)
        );
        CREATE TABLE IF NOT EXISTS oauth_flows (
            state_hash TEXT PRIMARY KEY,
            project TEXT NOT NULL,
            provider TEXT NOT NULL,
            code_verifier TEXT NOT NULL,
            nonce TEXT NOT NULL,
            return_to TEXT NOT NULL DEFAULT '/',
            created_at INTEGER NOT NULL DEFAULT (unixepoch()),
            expires_at INTEGER NOT NULL
        );",
    );
}

fn valid_provider(p: &str) -> bool {
    matches!(p, "github" | "google" | "custom")
}

fn load_provider(state: &AppState, project: &str, provider: &str) -> Option<ProviderConfig> {
    ensure_tables(state);
    let db = state.system_db.lock().expect("system db");
    db.query_row(
        "SELECT display_name, issuer, authorize_url, token_url, userinfo_url,
                client_id, client_secret, scopes, enabled
         FROM oauth_providers WHERE project = ?1 AND provider = ?2",
        rusqlite::params![project, provider],
        |row| {
            Ok(ProviderConfig {
                project: project.to_string(),
                provider: provider.to_string(),
                display_name: row.get(0)?,
                issuer: row.get(1)?,
                authorize_url: row.get(2)?,
                token_url: row.get(3)?,
                userinfo_url: row.get(4)?,
                client_id: row.get(5)?,
                client_secret: row.get(6)?,
                scopes: row.get(7)?,
                enabled: row.get::<_, i64>(8)? != 0,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

/// Providers an app may offer as login buttons (enabled +
/// configured only; unconfigured providers show no entry).
pub(crate) fn public_providers(state: &AppState, project: &str) -> Value {
    let mut out = Vec::new();
    for p in ["github", "google", "custom"] {
        if let Some(cfg) = load_provider(state, project, p) {
            if cfg.configured() {
                out.push(json!({
                    "id": cfg.provider,
                    "label": cfg.label(),
                    "start_url": format!(
                        "/api/projects/{project}/auth/oauth/{}/start", cfg.provider),
                }));
            }
        }
    }
    json!(out)
}

// ---------------------------------------------------------------------------
// URL helpers (no url crate: small, strict, purpose-built)
// ---------------------------------------------------------------------------

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn base64url(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0] as u32,
            *chunk.get(1).unwrap_or(&0) as u32,
            *chunk.get(2).unwrap_or(&0) as u32,
        ];
        let n = (b[0] << 16) | (b[1] << 8) | b[2];
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(T[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(T[n as usize & 63] as char);
        }
    }
    out
}

fn pkce_challenge(verifier: &str) -> String {
    let hex = sha256_hex(verifier.as_bytes());
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap_or(0))
        .collect();
    base64url(&bytes)
}

/// Provider endpoints must be https, except loopback http for
/// local development / mock providers.
fn valid_endpoint(url: &str) -> bool {
    if let Some(rest) = url.strip_prefix("https://") {
        return !rest.is_empty() && !rest.starts_with('/');
    }
    if let Some(rest) = url.strip_prefix("http://") {
        let host = rest.split(['/', ':', '?', '#']).next().unwrap_or("");
        return matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]");
    }
    false
}

/// Only same-site relative paths may be post-login targets.
fn safe_return_to(raw: Option<&String>, project: &str) -> String {
    let fallback = format!("/apps/{project}/");
    let Some(raw) = raw else { return fallback };
    let raw = raw.trim();
    if raw.starts_with('/')
        && !raw.starts_with("//")
        && !raw.contains('\\')
        && !raw.contains(char::is_whitespace)
        && raw.len() <= 512
    {
        raw.to_string()
    } else {
        fallback
    }
}

fn callback_url(state: &AppState, headers: &HeaderMap, project: &str, provider: &str) -> String {
    format!(
        "{}/api/projects/{project}/auth/oauth/{provider}/callback",
        auth::link_base(state, headers)
    )
}

// ---------------------------------------------------------------------------
// Endpoint resolution: explicit overrides > preset > OIDC discovery
// ---------------------------------------------------------------------------

struct Endpoints {
    authorize: String,
    token: String,
    userinfo: String,
    /// GitHub-only: verified-email lookup endpoint.
    emails: Option<String>,
}

fn preset_endpoints(provider: &str) -> Option<Endpoints> {
    match provider {
        "github" => Some(Endpoints {
            authorize: "https://github.com/login/oauth/authorize".into(),
            token: "https://github.com/login/oauth/access_token".into(),
            userinfo: "https://api.github.com/user".into(),
            emails: Some("https://api.github.com/user/emails".into()),
        }),
        "google" => Some(Endpoints {
            authorize: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token: "https://oauth2.googleapis.com/token".into(),
            userinfo: "https://openidconnect.googleapis.com/v1/userinfo".into(),
            emails: None,
        }),
        _ => None,
    }
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(10)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into()
}

fn http_get_json(url: &str, bearer: Option<&str>) -> Result<Value, String> {
    let agent = http_agent();
    let mut req = agent.get(url).header("Accept", "application/json");
    if let Some(t) = bearer {
        req = req.header("Authorization", format!("Bearer {t}"));
    }
    let mut resp = req
        .header("User-Agent", "jmspace-daemon")
        .call()
        .map_err(|e| format!("请求 {url} 失败：{e}"))?;
    let status = resp.status().as_u16();
    let body = resp
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_string()
        .map_err(|e| e.to_string())?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "请求 {url} 返回 HTTP {status}：{}",
            body.chars().take(200).collect::<String>()
        ));
    }
    serde_json::from_str(&body).map_err(|e| format!("{url} 返回非 JSON：{e}"))
}

/// Blocking (discovery fetch); call via spawn_blocking.
fn resolve_endpoints(cfg: &ProviderConfig) -> Result<Endpoints, String> {
    let preset = preset_endpoints(&cfg.provider);
    let pick = |explicit: &str, preset: Option<&String>| -> String {
        if !explicit.trim().is_empty() {
            explicit.trim().to_string()
        } else {
            preset.cloned().unwrap_or_default()
        }
    };
    let mut ep = Endpoints {
        authorize: pick(&cfg.authorize_url, preset.as_ref().map(|p| &p.authorize)),
        token: pick(&cfg.token_url, preset.as_ref().map(|p| &p.token)),
        userinfo: pick(&cfg.userinfo_url, preset.as_ref().map(|p| &p.userinfo)),
        emails: preset.and_then(|p| p.emails),
    };
    if (ep.authorize.is_empty() || ep.token.is_empty() || ep.userinfo.is_empty())
        && !cfg.issuer.trim().is_empty()
    {
        let issuer = cfg.issuer.trim().trim_end_matches('/');
        if !valid_endpoint(issuer) {
            return Err("issuer 必须是 https 地址（本地开发可用 http://127.0.0.1）".into());
        }
        let doc = http_get_json(&format!("{issuer}/.well-known/openid-configuration"), None)?;
        let get = |k: &str| {
            doc.get(k)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string()
        };
        if ep.authorize.is_empty() {
            ep.authorize = get("authorization_endpoint");
        }
        if ep.token.is_empty() {
            ep.token = get("token_endpoint");
        }
        if ep.userinfo.is_empty() {
            ep.userinfo = get("userinfo_endpoint");
        }
    }
    for (name, url) in [
        ("authorize_url", &ep.authorize),
        ("token_url", &ep.token),
        ("userinfo_url", &ep.userinfo),
    ] {
        if url.is_empty() {
            return Err(format!(
                "OAuth provider 未配置 {name}（自定义 provider 需填 issuer 做 OIDC discovery，或逐项填端点）"
            ));
        }
        if !valid_endpoint(url) {
            return Err(format!(
                "{name} 必须是 https 地址（本地开发可用 http://127.0.0.1）：{url}"
            ));
        }
    }
    Ok(ep)
}

// ---------------------------------------------------------------------------
// Start: GET /api/projects/{project}/auth/oauth/{provider}/start
// (browser navigation; no app token — state+PKCE protect the flow)
// ---------------------------------------------------------------------------

pub(crate) async fn start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((project, provider)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !valid_project_id(&project) || !valid_provider(&provider) {
        return error_page("OAuth 登录不可用", "项目或 provider 不存在。", "/");
    }
    let Some(cfg) = load_provider(&state, &project, &provider).filter(|c| c.configured()) else {
        return error_page(
            "OAuth 登录未配置",
            "该项目尚未在 Console 配置此 OAuth provider，或已被禁用。",
            &format!("/apps/{project}/"),
        );
    };
    let cfg2 = cfg.clone();
    let endpoints = match tokio::task::spawn_blocking(move || resolve_endpoints(&cfg2)).await {
        Ok(Ok(ep)) => ep,
        Ok(Err(msg)) => return error_page("OAuth 配置有误", &msg, &format!("/apps/{project}/")),
        Err(e) => return error_page("OAuth 登录失败", &e.to_string(), "/"),
    };
    let state_token = format!("jm_oauth_{}", random_hex(32));
    let verifier = base64url(&hex_bytes(&random_hex(32)));
    let nonce = random_hex(16);
    let return_to = safe_return_to(query.get("return_to"), &project);
    ensure_tables(&state);
    {
        let db = state.system_db.lock().expect("system db");
        let _ = db.execute(
            "DELETE FROM oauth_flows WHERE expires_at <= ?1",
            [now_secs()],
        );
        if db
            .execute(
                "INSERT INTO oauth_flows
             (state_hash, project, provider, code_verifier, nonce, return_to, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    sha256_hex(state_token.as_bytes()),
                    project,
                    provider,
                    verifier,
                    nonce,
                    return_to,
                    now_secs() + FLOW_TTL_SECS,
                ],
            )
            .is_err()
        {
            return error_page("OAuth 登录失败", "无法创建登录流程，请重试。", "/");
        }
    }
    let redirect_uri = callback_url(&state, &headers, &project, &provider);
    let sep = if endpoints.authorize.contains('?') {
        '&'
    } else {
        '?'
    };
    let authorize = format!(
        "{}{sep}response_type=code&client_id={}&redirect_uri={}&scope={}&state={}\
         &nonce={}&code_challenge={}&code_challenge_method=S256",
        endpoints.authorize,
        url_encode(&cfg.client_id),
        url_encode(&redirect_uri),
        url_encode(&cfg.scopes()),
        url_encode(&state_token),
        url_encode(&nonce),
        pkce_challenge(&verifier),
    );
    crate::logs::emit(
        &state,
        "info",
        "auth",
        Some(&project),
        format!("OAuth 登录发起（{}）", cfg.label()),
        json!({ "provider": provider }),
    );
    Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, authorize)
        .header(header::CACHE_CONTROL, "no-store")
        .header(
            header::SET_COOKIE,
            format!(
                "jm_oauth_state={state_token}; HttpOnly; SameSite=Lax; \
                 Path=/api/projects/{project}/auth/oauth; Max-Age={FLOW_TTL_SECS}{}",
                if is_https(&state, &headers) {
                    "; Secure"
                } else {
                    ""
                }
            ),
        )
        .body(Body::empty())
        .expect("response")
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap_or(0))
        .collect()
}

fn is_https(state: &AppState, headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("https"))
        .unwrap_or(false)
        || state
            .auth
            .public_url
            .as_deref()
            .map(|u| u.starts_with("https://"))
            .unwrap_or(false)
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';').find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

// ---------------------------------------------------------------------------
// Callback: GET .../auth/oauth/{provider}/callback?code=&state=
// ---------------------------------------------------------------------------

struct Flow {
    verifier: String,
    nonce: String,
    return_to: String,
}

/// Consume the flow atomically: a state works exactly once.
fn consume_flow(
    state: &AppState,
    project: &str,
    provider: &str,
    state_token: &str,
) -> Option<Flow> {
    ensure_tables(state);
    let db = state.system_db.lock().expect("system db");
    let hash = sha256_hex(state_token.as_bytes());
    let flow = db
        .query_row(
            "SELECT code_verifier, nonce, return_to FROM oauth_flows
             WHERE state_hash = ?1 AND project = ?2 AND provider = ?3 AND expires_at > ?4",
            rusqlite::params![hash, project, provider, now_secs()],
            |row| {
                Ok(Flow {
                    verifier: row.get(0)?,
                    nonce: row.get(1)?,
                    return_to: row.get(2)?,
                })
            },
        )
        .optional()
        .ok()
        .flatten()?;
    let changed = db
        .execute("DELETE FROM oauth_flows WHERE state_hash = ?1", [&hash])
        .unwrap_or(0);
    (changed == 1).then_some(flow)
}

struct Identity {
    subject: String,
    email: Option<String>,
    email_verified: bool,
}

/// Blocking token exchange + userinfo; call via spawn_blocking.
fn exchange_and_fetch(
    cfg: &ProviderConfig,
    endpoints: &Endpoints,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<Identity, String> {
    let agent = http_agent();
    let form = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}\
         &client_secret={}&code_verifier={}",
        url_encode(code),
        url_encode(redirect_uri),
        url_encode(&cfg.client_id),
        url_encode(&cfg.client_secret),
        url_encode(verifier),
    );
    let mut resp = agent
        .post(&endpoints.token)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .header("User-Agent", "jmspace-daemon")
        .send(form.as_str())
        .map_err(|e| format!("向 provider 换取 token 失败：{e}"))?;
    let status = resp.status().as_u16();
    let body = resp
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let token_json: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let access_token = token_json
        .get("access_token")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if !(200..300).contains(&status) || access_token.is_empty() {
        let detail = token_json
            .get("error_description")
            .or_else(|| token_json.get("error"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| body.chars().take(200).collect());
        return Err(format!("provider 拒绝授权码（HTTP {status}）：{detail}"));
    }
    let info = http_get_json(&endpoints.userinfo, Some(&access_token))?;
    // Subject: OIDC `sub`, GitHub numeric `id`.
    let subject = info
        .get("sub")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| {
            info.get("id").map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
        })
        .unwrap_or_default();
    if subject.is_empty() {
        return Err("provider userinfo 未返回用户标识（sub/id）".into());
    }
    let mut email = info
        .get("email")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let mut email_verified = info
        .get("email_verified")
        .map(|v| v.as_bool().unwrap_or(v.as_str() == Some("true")))
        .unwrap_or(false);
    // GitHub: profile email may be private/unverified; the
    // emails endpoint is authoritative for verification.
    if let Some(emails_url) = &endpoints.emails {
        if cfg.provider == "github" {
            if let Ok(list) = http_get_json(emails_url, Some(&access_token)) {
                if let Some(arr) = list.as_array() {
                    let pick = arr
                        .iter()
                        .find(|e| {
                            e.get("primary").and_then(|v| v.as_bool()) == Some(true)
                                && e.get("verified").and_then(|v| v.as_bool()) == Some(true)
                        })
                        .or_else(|| {
                            arr.iter()
                                .find(|e| e.get("verified").and_then(|v| v.as_bool()) == Some(true))
                        })
                        .or_else(|| {
                            arr.iter()
                                .find(|e| e.get("primary").and_then(|v| v.as_bool()) == Some(true))
                        });
                    if let Some(entry) = pick {
                        email = entry
                            .get("email")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        email_verified =
                            entry.get("verified").and_then(|v| v.as_bool()) == Some(true);
                    }
                }
            }
        }
    }
    Ok(Identity {
        subject,
        email,
        email_verified,
    })
}

fn ensure_identity_table(conn: &rusqlite::Connection) {
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS oauth_identities (
            provider TEXT NOT NULL,
            subject TEXT NOT NULL,
            user_id TEXT NOT NULL REFERENCES users(id),
            email TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL DEFAULT (unixepoch()),
            last_login_at INTEGER NOT NULL DEFAULT (unixepoch()),
            PRIMARY KEY (provider, subject)
        );",
    );
}

/// Resolve the identity to a project user per the merge policy
/// in the module docs. Returns (user, outcome) where outcome is
/// "identity" | "merged" | "created".
fn bind_identity(
    state: &AppState,
    project: &str,
    cfg: &ProviderConfig,
    identity: &Identity,
) -> Result<(UserInfo, &'static str), String> {
    // 1. Known identity.
    let bound: Option<UserInfo> = state
        .with_db(project, |conn| {
            ensure_identity_table(conn);
            Ok(conn
                .query_row(
                    "SELECT u.id, u.email, u.role, u.disabled, u.created_at,
                            (u.email_verified_at IS NOT NULL)
                     FROM oauth_identities i JOIN users u ON u.id = i.user_id
                     WHERE i.provider = ?1 AND i.subject = ?2",
                    rusqlite::params![cfg.provider, identity.subject],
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
                .map_err(|e| e.to_string())?)
        })
        .map_err(|(_, e)| e.0.error.clone())?;
    if let Some(user) = bound {
        if user.disabled {
            return Err("该账号已被管理员禁用，请联系管理员。".into());
        }
        let _ = state.with_db(project, |conn| {
            let _ = conn.execute(
                "UPDATE oauth_identities SET last_login_at = unixepoch()
                 WHERE provider = ?1 AND subject = ?2",
                rusqlite::params![cfg.provider, identity.subject],
            );
            Ok(())
        });
        return Ok((user, "identity"));
    }
    // 2. Email is required to create/merge an account.
    let email_raw = identity.email.clone().ok_or_else(|| {
        format!(
            "{} 未返回邮箱地址，无法创建账号。请确认授权时允许邮箱权限，或改用邮箱密码登录。",
            cfg.label()
        )
    })?;
    let email = auth::normalize_email(&email_raw)
        .ok_or_else(|| format!("{} 返回的邮箱格式不正确：{email_raw}", cfg.label()))?;
    let link = |user: &UserInfo| -> Result<(), String> {
        state
            .with_db(project, |conn| {
                ensure_identity_table(conn);
                conn.execute(
                    "INSERT INTO oauth_identities (provider, subject, user_id, email)
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![cfg.provider, identity.subject, user.id, email],
                )
                .map_err(|e| e.to_string())?;
                Ok(())
            })
            .map_err(|(_, e)| e.0.error.clone())
    };
    // 3. Same-email existing account: merge only when BOTH sides
    //    have a verified email (see module docs).
    if let Some(existing) = auth::find_user_by_email(state, project, &email) {
        if existing.disabled {
            return Err("该邮箱对应的账号已被管理员禁用，请联系管理员。".into());
        }
        if identity.email_verified && existing.email_verified {
            link(&existing)?;
            return Ok((existing, "merged"));
        }
        return Err(format!(
            "邮箱 {email} 已有账号，但{}，为防止账号被冒用未自动合并。\
             请先用邮箱密码登录，并在 Console 完成邮箱验证后再绑定 {}；\
             或联系管理员处理。",
            if !identity.email_verified {
                format!("{} 未验证该邮箱", cfg.label())
            } else {
                "本地账号邮箱尚未验证".to_string()
            },
            cfg.label()
        ));
    }
    // 4. New account, subject to registration policy (bootstrap
    //    first user always allowed -> admin).
    let bootstrap = auth::user_count(state, project) == 0;
    if !bootstrap {
        match auth::policy(state, project).registration.as_str() {
            "closed" => {
                return Err(
                    "该项目已关闭注册，OAuth 新账号无法创建，请联系管理员创建账号。".into(),
                );
            }
            "invite" => {
                return Err("该项目为邀请码注册，OAuth 无法直接创建新账号；\
                     请先用邀请码注册并验证邮箱，再用 OAuth 登录合并。"
                    .into());
            }
            _ => {}
        }
    }
    let user = auth::create_user(
        state,
        project,
        &email,
        // Random unusable password: OAuth-only account.
        &random_hex(32),
        None,
        identity.email_verified,
    )
    .map_err(|(_, e)| e.0.error.clone())?;
    link(&user)?;
    Ok((user, "created"))
}

pub(crate) async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((project, provider)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let app_home = format!("/apps/{project}/");
    if !valid_project_id(&project) || !valid_provider(&provider) {
        return error_page("OAuth 登录失败", "项目或 provider 不存在。", "/");
    }
    if let Some(provider_error) = query.get("error") {
        let detail = query
            .get("error_description")
            .cloned()
            .unwrap_or_else(|| provider_error.clone());
        return error_page("OAuth 授权未完成", &detail, &app_home);
    }
    // state: must match the browser cookie AND consume the
    // single-use server-side flow. Tampered/replayed state dies.
    let state_token = query.get("state").cloned().unwrap_or_default();
    let cookie_state = cookie_value(&headers, "jm_oauth_state").unwrap_or_default();
    if state_token.is_empty() || !crate::token_eq(&cookie_state, &state_token) {
        crate::logs::emit(
            &state,
            "warn",
            "auth",
            Some(&project),
            "OAuth 回调 state 与浏览器 cookie 不匹配，已拒绝",
            json!({ "provider": provider }),
        );
        return error_page(
            "OAuth 登录失败",
            "登录状态校验失败（state 不匹配），请回到应用重新发起登录。",
            &app_home,
        );
    }
    let Some(flow) = consume_flow(&state, &project, &provider, &state_token) else {
        crate::logs::emit(
            &state,
            "warn",
            "auth",
            Some(&project),
            "OAuth 回调 state 无效/过期/已使用，已拒绝",
            json!({ "provider": provider }),
        );
        return error_page(
            "OAuth 登录失败",
            "登录状态已失效或已被使用，请回到应用重新发起登录。",
            &app_home,
        );
    };
    let _ = &flow.nonce; // bound into the authorize request; identity comes from userinfo
    let code = query.get("code").cloned().unwrap_or_default();
    if code.is_empty() {
        return error_page("OAuth 登录失败", "provider 未返回授权码。", &app_home);
    }
    let Some(cfg) = load_provider(&state, &project, &provider).filter(|c| c.configured()) else {
        return error_page(
            "OAuth 登录未配置",
            "provider 配置已被移除或禁用。",
            &app_home,
        );
    };
    let redirect_uri = callback_url(&state, &headers, &project, &provider);
    let cfg2 = cfg.clone();
    let identity = tokio::task::spawn_blocking(move || {
        let endpoints = resolve_endpoints(&cfg2)?;
        exchange_and_fetch(&cfg2, &endpoints, &code, &flow.verifier, &redirect_uri)
    })
    .await;
    let identity = match identity {
        Ok(Ok(id)) => id,
        Ok(Err(msg)) => {
            crate::logs::emit(
                &state,
                "error",
                "auth",
                Some(&project),
                format!("OAuth token 交换/userinfo 失败：{msg}"),
                json!({ "provider": provider }),
            );
            return error_page("OAuth 登录失败", &msg, &app_home);
        }
        Err(e) => return error_page("OAuth 登录失败", &e.to_string(), &app_home),
    };
    let (user, outcome) = match bind_identity(&state, &project, &cfg, &identity) {
        Ok(pair) => pair,
        Err(msg) => {
            crate::logs::emit(
                &state,
                "warn",
                "auth",
                Some(&project),
                format!("OAuth 账号绑定被拒：{msg}"),
                json!({ "provider": provider, "email": identity.email }),
            );
            return error_page("OAuth 登录未完成", &msg, &app_home);
        }
    };
    // Verification policy `required`: an unverified provider
    // email does not get a session until verified (same rule as
    // password login; only bites when SMTP can deliver).
    if auth::policy(&state, &project).verify_policy == "required"
        && auth::mail_configured(&state)
        && !user.email_verified
    {
        return error_page(
            "邮箱尚未验证",
            "账号已创建/绑定，但该项目要求验证邮箱后才能登录。请查收验证邮件，或联系管理员在 Console 手动验证。",
            &app_home,
        );
    }
    let (token, _expires) = match auth::create_session(&state, &project, &user.id) {
        Ok(pair) => pair,
        Err((_, e)) => return error_page("OAuth 登录失败", &e.0.error, &app_home),
    };
    crate::logs::emit(
        &state,
        "info",
        "auth",
        Some(&project),
        format!("OAuth 登录成功（{}，{outcome}）", cfg.label()),
        json!({ "provider": provider, "email": user.email, "role": user.role, "outcome": outcome }),
    );
    crate::messaging::emit_event(
        &state,
        &project,
        "user.login",
        json!({ "id": user.id, "email": user.email, "via": format!("oauth:{provider}") }),
    );
    Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, flow.return_to.clone())
        .header(header::CACHE_CONTROL, "no-store")
        .header(
            header::SET_COOKIE,
            auth::session_cookie_header(&state, &project, &token, auth::SESSION_TTL_SECS, &headers),
        )
        .header(
            header::SET_COOKIE,
            format!(
                "jm_oauth_state=; HttpOnly; SameSite=Lax; \
                 Path=/api/projects/{project}/auth/oauth; Max-Age=0"
            ),
        )
        .body(Body::empty())
        .expect("response")
}

fn error_page(title: &str, message: &str, back: &str) -> Response {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let html = format!(
        r#"<!DOCTYPE html><html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{} · jmspace</title>
<style>body{{font-family:-apple-system,"PingFang SC","Microsoft YaHei",sans-serif;
background:#f5f6f8;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0}}
.card{{background:#fff;border-radius:16px;padding:28px;width:min(420px,90vw);
box-shadow:0 8px 32px rgba(0,0,0,.12)}}h1{{font-size:18px;margin:0 0 8px}}
p{{font-size:13px;color:#5f6368;line-height:1.7}}
a{{display:block;text-align:center;padding:11px;border-radius:10px;background:#1a73e8;
color:#fff;font-size:14px;text-decoration:none;margin-top:16px}}</style>
</head><body><div class="card"><h1>{}</h1><p>{}</p>
<a href="{}">回到应用</a></div></body></html>"#,
        esc(title),
        esc(title),
        esc(message),
        esc(back),
    );
    Response::builder()
        .status(StatusCode::BAD_REQUEST)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(html))
        .expect("response")
}

// ---------------------------------------------------------------------------
// Console configuration: /api/console/projects/{project}/oauth-providers
// (behind console session + CSRF; secret write-only)
// ---------------------------------------------------------------------------

pub(crate) async fn console_list(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    if !valid_project_id(&project) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
    }
    let providers: Vec<Value> = ["github", "google", "custom"]
        .iter()
        .map(|p| {
            load_provider(&state, &project, p)
                .unwrap_or(ProviderConfig {
                    project: project.clone(),
                    provider: p.to_string(),
                    display_name: String::new(),
                    issuer: if *p == "google" {
                        "https://accounts.google.com".into()
                    } else {
                        String::new()
                    },
                    authorize_url: String::new(),
                    token_url: String::new(),
                    userinfo_url: String::new(),
                    client_id: String::new(),
                    client_secret: String::new(),
                    scopes: String::new(),
                    enabled: false,
                })
                .to_json()
        })
        .collect();
    Ok(Json(json!({
        "project": project,
        "providers": providers,
        "merge_policy": "同邮箱仅当 provider 已验证邮箱且本地账号邮箱已验证时才自动合并；\
                         否则拒绝并说明原因，不会静默合并或建重复账号",
    })))
}

/// `PUT .../oauth-providers/{provider}` — empty client_secret
/// keeps the stored one; secret is never returned.
pub(crate) async fn console_save(
    State(state): State<AppState>,
    Path((project, provider)): Path<(String, String)>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    if !valid_project_id(&project) || !valid_provider(&provider) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project/provider"));
    }
    let get = |k: &str| {
        req.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let existing = load_provider(&state, &project, &provider);
    let mut cfg = ProviderConfig {
        project: project.clone(),
        provider: provider.clone(),
        display_name: get("display_name"),
        issuer: get("issuer"),
        authorize_url: get("authorize_url"),
        token_url: get("token_url"),
        userinfo_url: get("userinfo_url"),
        client_id: get("client_id"),
        client_secret: {
            let provided = get("client_secret");
            if provided.is_empty() {
                existing
                    .as_ref()
                    .map(|c| c.client_secret.clone())
                    .unwrap_or_default()
            } else {
                provided
            }
        },
        scopes: get("scopes"),
        enabled: req
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    };
    if cfg.enabled && (cfg.client_id.is_empty() || cfg.client_secret.is_empty()) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "启用 OAuth 前须填写 client_id 和 client_secret",
        ));
    }
    if provider == "custom"
        && cfg.enabled
        && cfg.issuer.is_empty()
        && (cfg.authorize_url.is_empty() || cfg.token_url.is_empty() || cfg.userinfo_url.is_empty())
    {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "自定义 provider 须填 issuer（OIDC discovery）或完整的 authorize/token/userinfo 端点",
        ));
    }
    for (name, url) in [
        ("issuer", &cfg.issuer),
        ("authorize_url", &cfg.authorize_url),
        ("token_url", &cfg.token_url),
        ("userinfo_url", &cfg.userinfo_url),
    ] {
        if !url.is_empty() && !valid_endpoint(url) {
            return Err(err(
                StatusCode::BAD_REQUEST,
                &format!("{name} 必须是 https 地址（本地开发可用 http://127.0.0.1）"),
            ));
        }
    }
    if cfg.display_name.chars().count() > 40 {
        cfg.display_name = cfg.display_name.chars().take(40).collect();
    }
    ensure_tables(&state);
    {
        let db = state.system_db.lock().expect("system db");
        db.execute(
            "INSERT INTO oauth_providers
             (project, provider, display_name, issuer, authorize_url, token_url,
              userinfo_url, client_id, client_secret, scopes, enabled, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,unixepoch())
             ON CONFLICT(project, provider) DO UPDATE SET
               display_name=?3, issuer=?4, authorize_url=?5, token_url=?6,
               userinfo_url=?7, client_id=?8, client_secret=?9, scopes=?10,
               enabled=?11, updated_at=unixepoch()",
            rusqlite::params![
                cfg.project,
                cfg.provider,
                cfg.display_name,
                cfg.issuer,
                cfg.authorize_url,
                cfg.token_url,
                cfg.userinfo_url,
                cfg.client_id,
                cfg.client_secret,
                cfg.scopes,
                cfg.enabled as i64,
            ],
        )
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    }
    crate::logs::emit(
        &state,
        "info",
        "auth",
        Some(&project),
        format!(
            "OAuth provider 配置已保存（{}，enabled={}）",
            cfg.label(),
            cfg.enabled
        ),
        json!({ "provider": provider, "enabled": cfg.enabled }),
    );
    Ok(Json(json!({ "provider": cfg.to_json() })))
}

pub(crate) async fn console_delete(
    State(state): State<AppState>,
    Path((project, provider)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    if !valid_project_id(&project) || !valid_provider(&provider) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project/provider"));
    }
    ensure_tables(&state);
    let db = state.system_db.lock().expect("system db");
    let changed = db
        .execute(
            "DELETE FROM oauth_providers WHERE project = ?1 AND provider = ?2",
            rusqlite::params![project, provider],
        )
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    if changed == 0 {
        return Err(err(StatusCode::NOT_FOUND, "provider 未配置"));
    }
    Ok(Json(json!({ "ok": true })))
}

impl IntoResponse for ProviderConfig {
    fn into_response(self) -> Response {
        Json(self.to_json()).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_known_vector() {
        // RFC 7636 appendix B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn return_to_must_be_relative() {
        assert_eq!(
            safe_return_to(Some(&"/apps/bitable/".into()), "bitable"),
            "/apps/bitable/"
        );
        assert_eq!(
            safe_return_to(Some(&"https://evil.example/".into()), "bitable"),
            "/apps/bitable/"
        );
        assert_eq!(
            safe_return_to(Some(&"//evil.example/".into()), "bitable"),
            "/apps/bitable/"
        );
        assert_eq!(safe_return_to(None, "bitable"), "/apps/bitable/");
    }

    #[test]
    fn endpoint_validation() {
        assert!(valid_endpoint("https://github.com/login/oauth/authorize"));
        assert!(valid_endpoint("http://127.0.0.1:9999/authorize"));
        assert!(!valid_endpoint("http://evil.example/authorize"));
        assert!(!valid_endpoint("javascript:alert(1)"));
    }
}
