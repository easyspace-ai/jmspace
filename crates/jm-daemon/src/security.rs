//! Security hardening layer (night slice 25, audit:
//! docs/security-audit-2027-01-01.md).
//!
//! One outermost middleware owns the cross-cutting HTTP policy so
//! no route can forget it:
//!
//! - **Rate limiting** on the API surface (`/api/*`, console
//!   login): fixed 60s windows keyed by client IP, by project
//!   (path segment) and by credential fingerprint (hash of the
//!   bearer token — the token itself is never stored). Any
//!   dimension over its budget gets `429` + `Retry-After`.
//!   Budgets are generous by default (local base + SDK polling)
//!   and configurable: `JM_RATE_LIMIT_IP_PER_MIN`,
//!   `JM_RATE_LIMIT_PROJECT_PER_MIN`,
//!   `JM_RATE_LIMIT_CREDENTIAL_PER_MIN` (0 disables a dimension).
//!   Client IP is the TCP peer; `X-Forwarded-For` is honored
//!   only with `JM_TRUST_PROXY=1` (behind a known reverse proxy),
//!   otherwise a client could spoof its way out of the IP budget.
//!   Auth endpoints keep their own stricter failure limits.
//! - **CORS**: no `Access-Control-*` headers at all by default
//!   (apps are same-origin with the daemon; cross-origin reads
//!   stay blocked). `--cors-origins a,b` / `JM_CORS_ORIGINS`
//!   whitelists exact origins for standalone SDK use; preflight
//!   is answered only for whitelisted origins, credentials are
//!   never allowed (bearer tokens, not cookies, cross origins).
//! - **Security headers** on every response:
//!   `X-Content-Type-Options: nosniff`,
//!   `Referrer-Policy: no-referrer`,
//!   `Permissions-Policy` (camera/mic/geo/payment off),
//!   `X-Frame-Options` (DENY for console/auth pages, SAMEORIGIN
//!   elsewhere), and a CSP for HTML that does not already carry
//!   one (Console and AI/MCP apps keep their stricter policies;
//!   builtin/user apps get same-origin + inline + Google Fonts,
//!   which bitable's index.html uses).
//!
//! Request-body size caps live in main.rs (`DefaultBodyLimit`:
//! 4 MiB global, 32 MiB file upload, backup import keeps its
//! own 512 MiB route cap).

use crate::{AppState, err, request_token, sha256_hex};
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

pub(crate) const WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
pub(crate) struct RateLimits {
    pub(crate) ip_per_min: u32,
    pub(crate) project_per_min: u32,
    pub(crate) credential_per_min: u32,
    pub(crate) trust_proxy: bool,
}

impl RateLimits {
    pub(crate) fn from_env() -> Self {
        fn budget(name: &str, default: u32) -> u32 {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(default)
        }
        Self {
            ip_per_min: budget("JM_RATE_LIMIT_IP_PER_MIN", 3000),
            project_per_min: budget("JM_RATE_LIMIT_PROJECT_PER_MIN", 3000),
            credential_per_min: budget("JM_RATE_LIMIT_CREDENTIAL_PER_MIN", 3000),
            trust_proxy: std::env::var("JM_TRUST_PROXY")
                .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
                .unwrap_or(false),
        }
    }
}

/// Fixed-window counter map. Entries expire with their window;
/// the map is pruned opportunistically so a flood of distinct
/// keys cannot grow it without bound.
#[derive(Default)]
pub(crate) struct RateLimiter {
    windows: Mutex<HashMap<String, (Instant, u32)>>,
}

impl RateLimiter {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Record one hit; `Err(retry_after_secs)` when over budget.
    /// A budget of 0 disables the dimension.
    pub(crate) fn hit(&self, key: &str, budget: u32) -> Result<(), u64> {
        if budget == 0 {
            return Ok(());
        }
        let now = Instant::now();
        let mut map = self.windows.lock().expect("rate limiter");
        if map.len() > 8192 {
            map.retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
        }
        let entry = map.entry(key.to_string()).or_insert((now, 0));
        if now.duration_since(entry.0) >= WINDOW {
            *entry = (now, 0);
        }
        entry.1 += 1;
        if entry.1 > budget {
            let retry = WINDOW
                .saturating_sub(now.duration_since(entry.0))
                .as_secs()
                .max(1);
            Err(retry)
        } else {
            Ok(())
        }
    }
}

fn client_ip(req: &Request, trust_proxy: bool) -> String {
    if trust_proxy
        && let Some(xff) = req
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
        && let Some(first) = xff.split(',').next().map(str::trim)
        && !first.is_empty()
    {
        return first.to_string();
    }
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn project_of(path: &str) -> Option<&str> {
    let mut seg = path.split('/').filter(|s| !s.is_empty());
    match (seg.next(), seg.next(), seg.next()) {
        (Some("api"), Some("projects"), Some(p)) => Some(p),
        (Some("api"), Some("console"), Some("projects")) => seg.next(),
        _ => None,
    }
}

fn rate_limited_response(retry_after: u64, dimension: &str) -> Response {
    let mut resp = err(
        StatusCode::TOO_MANY_REQUESTS,
        &format!("请求过于频繁（{dimension} 限流），请稍后再试"),
    )
    .into_response();
    if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

/// CSP for app HTML without its own policy. Inline script/style
/// stay allowed (zero-build single-file apps, token injection);
/// network egress is same-origin only, so an app page cannot
/// exfiltrate its capability token to a third party via fetch.
/// Images/media may load https (user-pasted attachment URLs),
/// fonts allow Google Fonts (bitable).
pub(crate) const APP_CSP: &str = "default-src 'self' 'unsafe-inline' data: blob:; \
     connect-src 'self'; img-src 'self' data: blob: https:; \
     media-src 'self' data: blob: https:; \
     style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; \
     font-src 'self' data: https://fonts.gstatic.com; \
     frame-ancestors 'self'; base-uri 'self'; form-action 'self'";

fn apply_security_headers(req_path: &str, resp: &mut Response) {
    let headers = resp.headers_mut();
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert(HeaderValue::from_static("nosniff"));
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("no-referrer"));
    headers
        .entry("permissions-policy")
        .or_insert(HeaderValue::from_static(
            "camera=(), microphone=(), geolocation=(), payment=()",
        ));
    let frame = if req_path.starts_with("/console") || req_path.starts_with("/auth/") {
        "DENY"
    } else {
        "SAMEORIGIN"
    };
    headers
        .entry(header::X_FRAME_OPTIONS)
        .or_insert(HeaderValue::from_static(frame));
    let is_html = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("text/html"));
    if is_html && !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(APP_CSP),
        );
    }
}

/// Outermost middleware: CORS preflight/headers, rate limiting,
/// security headers. Runs before host_guard so even rejected
/// responses carry the headers (but rate limiting counts API
/// attempts regardless of host validity — a rebinding probe
/// still burns budget).
pub(crate) async fn security_layer(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let cors_origin = origin
        .as_deref()
        .filter(|o| state.auth.cors_origins.iter().any(|allowed| allowed == o))
        .map(str::to_string);

    // Preflight: only whitelisted origins get an answer; others
    // fall through to routing (405, no CORS headers) exactly as
    // before this layer existed.
    if req.method() == Method::OPTIONS
        && origin.is_some()
        && req
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
        && let Some(allowed) = &cors_origin
    {
        let mut resp = Response::new(axum::body::Body::empty());
        *resp.status_mut() = StatusCode::NO_CONTENT;
        let h = resp.headers_mut();
        if let Ok(v) = HeaderValue::from_str(allowed) {
            h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
        }
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("authorization, content-type, x-csrf-token"),
        );
        h.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
        h.insert(header::VARY, HeaderValue::from_static("Origin"));
        apply_security_headers(&path, &mut resp);
        return resp;
    }

    let is_api = path.starts_with("/api/") || path == "/console/login";
    if is_api {
        let limits = state.auth.rate_limits;
        let ip = client_ip(&req, limits.trust_proxy);
        let checks: [(&str, String, u32); 3] = [
            ("IP", format!("ip:{ip}"), limits.ip_per_min),
            (
                "project",
                project_of(&path)
                    .map(|p| format!("project:{p}"))
                    .unwrap_or_default(),
                limits.project_per_min,
            ),
            (
                "credential",
                request_token(&req)
                    .map(|t| format!("cred:{}", &sha256_hex(t.as_bytes())[..16]))
                    .unwrap_or_default(),
                limits.credential_per_min,
            ),
        ];
        for (dimension, key, budget) in checks {
            if key.is_empty() {
                continue;
            }
            if let Err(retry) = state.rate_limiter.hit(&key, budget) {
                crate::logs::emit(
                    &state,
                    "warn",
                    "security",
                    project_of(&path),
                    format!("API 限流触发（{dimension}）"),
                    serde_json::json!({ "path": path, "ip": ip }),
                );
                let mut resp = rate_limited_response(retry, dimension);
                apply_security_headers(&path, &mut resp);
                return resp;
            }
        }
    }

    let mut resp = next.run(req).await;
    if let Some(allowed) = &cors_origin
        && let Ok(v) = HeaderValue::from_str(allowed)
    {
        let h = resp.headers_mut();
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
        h.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    apply_security_headers(&path, &mut resp);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_budgets_and_disable() {
        let rl = RateLimiter::new();
        assert!(rl.hit("k", 2).is_ok());
        assert!(rl.hit("k", 2).is_ok());
        assert!(rl.hit("k", 2).is_err());
        // Other keys and disabled dimensions are unaffected.
        assert!(rl.hit("other", 2).is_ok());
        for _ in 0..100 {
            assert!(rl.hit("off", 0).is_ok());
        }
    }

    #[test]
    fn project_extraction() {
        assert_eq!(project_of("/api/projects/bitable/kv"), Some("bitable"));
        assert_eq!(
            project_of("/api/console/projects/notes/users"),
            Some("notes")
        );
        assert_eq!(project_of("/api/apps"), None);
        assert_eq!(project_of("/console/login"), None);
    }
}
