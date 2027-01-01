//! Outbound webhooks + email sending (Messaging).
//!
//! Webhooks: project-level subscriptions to daemon events
//! (`document.created/updated/deleted`, `kv.set/deleted`,
//! `user.created`, `task.succeeded/failed`; wildcards `document.*`,
//! `kv.*`, `user.*`, `task.*`, `*`). Each matching event creates a
//! delivery row in system.db and a background thread POSTs the JSON
//! payload `{id, event, project, ts, data}` with headers
//! `X-JM-Event`, `X-JM-Delivery` and
//! `X-JM-Signature: sha256=<HMAC-SHA256(secret, body)>` so receivers
//! can verify authenticity. Non-2xx / transport errors retry with
//! exponential backoff (base `JM_WEBHOOK_RETRY_BASE_MS`, default
//! 1s, doubling, 5 attempts); every attempt lands in the delivery
//! log. Pending deliveries resume after a daemon restart.
//!
//! SSRF: target URLs go through the same validation as crawl jobs
//! (jm-headless `validate_outbound_url`: http(s) only, no URL
//! credentials, every resolved address vetted, private/loopback/
//! metadata refused) at subscription creation AND before every
//! delivery attempt (DNS-rebinding re-check; the residual
//! resolve-then-connect TOCTOU is the same one documented for
//! crawl). Redirects are never followed. `allow_private` (local
//! receivers) can only be set from the Console / master surface —
//! app tokens and API keys can never opt a subscription into
//! private addresses. The signing secret is stored in system.db
//! (HMAC needs the plaintext) and shown only once at creation.
//!
//! Email: SMTP config in `<data-dir>/smtp.json` (0600) or
//! `JM_SMTP_*` env (env wins), managed from the Console. Apps with
//! the `mail.send` manifest permission call
//! `POST /api/projects/{p}/mail/send` (SDK `base.mail.send`, JS
//! functions `base.mail.send`) with `{to, subject, text?, html?,
//! vars?}`; `{{var}}` placeholders in subject/text/html are filled
//! from `vars` (a missing variable is an explicit 400, never a
//! silently blank mail). Unconfigured SMTP is an explicit 503
//! `mail_not_configured`. Sends are rate-limited per project and
//! every attempt is logged. Transports: plain, STARTTLS and
//! implicit TLS (rustls + webpki roots); AUTH PLAIN/LOGIN.

use crate::{AppState, err, err_code, random_hex, sha256_hex, unix_millis};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use jm_contracts::{ApiError, valid_project_id};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::time::Duration;

type ApiResult<T> = Result<T, (StatusCode, Json<ApiError>)>;

pub(crate) const KNOWN_EVENTS: &[&str] = &[
    "document.created",
    "document.updated",
    "document.deleted",
    "kv.set",
    "kv.deleted",
    "user.created",
    "task.succeeded",
    "task.failed",
];
const MAX_ATTEMPTS: i64 = 5;
const MAIL_RATE_PER_HOUR: i64 = 60;

pub(crate) fn ensure_schema(conn: &Connection) {
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS webhook_subscriptions (
            id TEXT PRIMARY KEY,
            project TEXT NOT NULL,
            url TEXT NOT NULL,
            events TEXT NOT NULL,
            secret TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            allow_private INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL DEFAULT (unixepoch())
        );
        CREATE INDEX IF NOT EXISTS idx_wh_sub_project
            ON webhook_subscriptions(project, enabled);
        CREATE TABLE IF NOT EXISTS webhook_deliveries (
            id TEXT PRIMARY KEY,
            subscription_id TEXT NOT NULL,
            project TEXT NOT NULL,
            event TEXT NOT NULL,
            url TEXT NOT NULL,
            payload TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            attempts INTEGER NOT NULL DEFAULT 0,
            last_status INTEGER,
            last_error TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL DEFAULT (unixepoch()),
            updated_at INTEGER NOT NULL DEFAULT (unixepoch())
        );
        CREATE INDEX IF NOT EXISTS idx_wh_del_project
            ON webhook_deliveries(project, created_at);
        CREATE TABLE IF NOT EXISTS mail_logs (
            id TEXT PRIMARY KEY,
            project TEXT NOT NULL,
            to_addr TEXT NOT NULL,
            subject TEXT NOT NULL,
            status TEXT NOT NULL,
            error TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL DEFAULT (unixepoch())
        );
        CREATE INDEX IF NOT EXISTS idx_mail_logs_project
            ON mail_logs(project, created_at);",
    );
}

fn now_secs() -> i64 {
    (unix_millis() / 1000) as i64
}

fn body_str(req: &Value, key: &str) -> String {
    req.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn check_project(project: &str) -> ApiResult<()> {
    if valid_project_id(project) {
        Ok(())
    } else {
        Err(err(StatusCode::BAD_REQUEST, "invalid project id"))
    }
}

// ---------------------------------------------------------------------------
// HMAC-SHA256 (built on the daemon's SHA-256; verified against the
// RFC 4231 test vector in unit tests)
// ---------------------------------------------------------------------------

fn hex_decode(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

pub(crate) fn hmac_sha256_hex(key: &[u8], msg: &[u8]) -> String {
    let mut k: Vec<u8> = if key.len() > 64 {
        hex_decode(&sha256_hex(key))
    } else {
        key.to_vec()
    };
    k.resize(64, 0);
    let ipad: Vec<u8> = k.iter().map(|b| b ^ 0x36).collect();
    let opad: Vec<u8> = k.iter().map(|b| b ^ 0x5c).collect();
    let mut inner = ipad;
    inner.extend_from_slice(msg);
    let inner_hash = hex_decode(&sha256_hex(&inner));
    let mut outer = opad;
    outer.extend_from_slice(&inner_hash);
    sha256_hex(&outer)
}

// ---------------------------------------------------------------------------
// Webhook subscriptions + deliveries
// ---------------------------------------------------------------------------

struct Subscription {
    id: String,
    project: String,
    url: String,
    events: Vec<String>,
    secret: String,
    enabled: bool,
    allow_private: bool,
    created_at: i64,
}

impl Subscription {
    fn to_json(&self, reveal_secret: bool) -> Value {
        json!({
            "id": self.id,
            "project": self.project,
            "url": self.url,
            "events": self.events,
            "secret": if reveal_secret { json!(self.secret) } else { Value::Null },
            "enabled": self.enabled,
            "allow_private": self.allow_private,
            "created_at": self.created_at,
        })
    }
    fn wants(&self, event: &str) -> bool {
        self.events.iter().any(|e| {
            e == "*"
                || e == event
                || e.strip_suffix(".*")
                    .is_some_and(|prefix| event.starts_with(&format!("{prefix}.")))
        })
    }
}

fn sub_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Subscription> {
    let events_raw: String = row.get(3)?;
    Ok(Subscription {
        id: row.get(0)?,
        project: row.get(1)?,
        url: row.get(2)?,
        events: serde_json::from_str(&events_raw).unwrap_or_default(),
        secret: row.get(4)?,
        enabled: row.get::<_, i64>(5)? != 0,
        allow_private: row.get::<_, i64>(6)? != 0,
        created_at: row.get(7)?,
    })
}

const SUB_COLS: &str = "id, project, url, events, secret, enabled, allow_private, created_at";

fn validate_events(raw: &Value) -> ApiResult<Vec<String>> {
    let Some(arr) = raw.as_array() else {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "events 须为数组，如 [\"document.created\",\"task.*\"]",
        ));
    };
    let mut out: Vec<String> = Vec::new();
    for v in arr {
        let Some(e) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(err(StatusCode::BAD_REQUEST, "events 元素须为非空字符串"));
        };
        let ok = KNOWN_EVENTS.contains(&e)
            || matches!(e, "*" | "document.*" | "kv.*" | "user.*" | "task.*");
        if !ok {
            return Err(err(
                StatusCode::BAD_REQUEST,
                &format!(
                    "未知事件 {e:?}；可选：{} 及 document.*/kv.*/user.*/task.*/*",
                    KNOWN_EVENTS.join(", ")
                ),
            ));
        }
        if !out.iter().any(|x| x == e) {
            out.push(e.to_string());
        }
    }
    if out.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "events 不能为空"));
    }
    Ok(out)
}

fn create_subscription(
    state: &AppState,
    project: &str,
    req: &Value,
    allow_private_permitted: bool,
) -> ApiResult<Subscription> {
    check_project(project)?;
    let url = body_str(req, "url");
    if url.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "url 必填"));
    }
    let events = validate_events(req.get("events").unwrap_or(&Value::Null))?;
    // Only the Console/master surface may opt into private targets;
    // an app-supplied flag is ignored, never honoured.
    let allow_private = allow_private_permitted
        && req
            .get("allow_private")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    jm_headless::validate_outbound_url(&url, allow_private).map_err(|e| {
        err(
            StatusCode::BAD_REQUEST,
            &format!("webhook URL 未通过 SSRF 校验：{e}"),
        )
    })?;
    let secret = {
        let given = body_str(req, "secret");
        if given.is_empty() {
            format!("whsec_{}", random_hex(24))
        } else if given.len() < 8 {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "secret 至少 8 个字符（或留空由 daemon 生成）",
            ));
        } else {
            given
        }
    };
    let sub = Subscription {
        id: format!("wh-{}", &random_hex(8)),
        project: project.to_string(),
        url,
        events,
        secret,
        enabled: true,
        allow_private,
        created_at: now_secs(),
    };
    {
        let conn = state.system_db.lock().expect("system db");
        ensure_schema(&conn);
        conn.execute(
            "INSERT INTO webhook_subscriptions \
             (id, project, url, events, secret, enabled, allow_private, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7)",
            rusqlite::params![
                sub.id,
                sub.project,
                sub.url,
                serde_json::to_string(&sub.events).unwrap_or_else(|_| "[]".into()),
                sub.secret,
                sub.allow_private as i64,
                sub.created_at
            ],
        )
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    }
    crate::logs::emit(
        state,
        "info",
        "webhook",
        Some(project),
        format!("创建 webhook 订阅 {} -> {}", sub.id, sub.url),
        json!({ "subscription_id": sub.id, "events": sub.events }),
    );
    Ok(sub)
}

fn list_subscriptions(state: &AppState, project: &str) -> Vec<Subscription> {
    let conn = state.system_db.lock().expect("system db");
    ensure_schema(&conn);
    let Ok(mut stmt) = conn.prepare(&format!(
        "SELECT {SUB_COLS} FROM webhook_subscriptions \
         WHERE project = ?1 ORDER BY created_at DESC"
    )) else {
        return Vec::new();
    };
    let rows = stmt.query_map([project], sub_from_row);
    match rows {
        Ok(rows) => rows.flatten().collect(),
        Err(_) => Vec::new(),
    }
}

fn get_subscription(state: &AppState, project: &str, id: &str) -> Option<Subscription> {
    let conn = state.system_db.lock().expect("system db");
    ensure_schema(&conn);
    conn.query_row(
        &format!("SELECT {SUB_COLS} FROM webhook_subscriptions WHERE project = ?1 AND id = ?2"),
        rusqlite::params![project, id],
        sub_from_row,
    )
    .optional()
    .ok()
    .flatten()
}

/// Queue one delivery and start its background retry loop.
fn queue_delivery(state: &AppState, sub: &Subscription, event: &str, data: Value) -> String {
    let delivery_id = format!("dlv-{}", &random_hex(8));
    let payload = json!({
        "id": delivery_id,
        "event": event,
        "project": sub.project,
        "ts": now_secs(),
        "data": data,
    });
    {
        let conn = state.system_db.lock().expect("system db");
        ensure_schema(&conn);
        let _ = conn.execute(
            "INSERT INTO webhook_deliveries \
             (id, subscription_id, project, event, url, payload, status) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending')",
            rusqlite::params![
                delivery_id,
                sub.id,
                sub.project,
                event,
                sub.url,
                payload.to_string()
            ],
        );
        // Ring-retain the delivery log per project (newest 500).
        let _ = conn.execute(
            "DELETE FROM webhook_deliveries WHERE project = ?1 AND id NOT IN \
             (SELECT id FROM webhook_deliveries WHERE project = ?1 \
              ORDER BY created_at DESC, rowid DESC LIMIT 500)",
            [&sub.project],
        );
    }
    spawn_delivery(state.clone(), delivery_id.clone());
    delivery_id
}

/// Fan one daemon event out to matching enabled subscriptions.
/// Called from the realtime publish points, auth (user.created)
/// and the task engine (task.succeeded/failed). Never blocks the
/// caller: deliveries run on background threads.
pub(crate) fn emit_event(state: &AppState, project: &str, event: &str, data: Value) {
    for sub in list_subscriptions(state, project) {
        if sub.enabled && sub.wants(event) {
            queue_delivery(state, &sub, event, data.clone());
        }
    }
}

/// Resume deliveries that were pending/retrying at shutdown.
pub(crate) fn resume_pending(state: &AppState) {
    let ids: Vec<String> = {
        let conn = state.system_db.lock().expect("system db");
        ensure_schema(&conn);
        let Ok(mut stmt) = conn.prepare(
            "SELECT id FROM webhook_deliveries \
             WHERE status IN ('pending','retrying') ORDER BY created_at",
        ) else {
            return;
        };
        let rows = stmt.query_map([], |row| row.get::<_, String>(0));
        match rows {
            Ok(rows) => rows.flatten().collect(),
            Err(_) => Vec::new(),
        }
    };
    for id in ids {
        spawn_delivery(state.clone(), id);
    }
}

fn retry_base_ms() -> u64 {
    std::env::var("JM_WEBHOOK_RETRY_BASE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000)
        .clamp(10, 60_000)
}

fn spawn_delivery(state: AppState, delivery_id: String) {
    std::thread::spawn(move || deliver_loop(&state, &delivery_id));
}

fn deliver_loop(state: &AppState, delivery_id: &str) {
    loop {
        // Load the delivery + its subscription (secret/allow_private
        // may have changed; a deleted subscription ends the loop).
        let loaded = {
            let conn = state.system_db.lock().expect("system db");
            ensure_schema(&conn);
            conn.query_row(
                "SELECT d.subscription_id, d.project, d.event, d.url, d.payload, \
                        d.attempts, s.secret, s.allow_private, s.enabled \
                 FROM webhook_deliveries d \
                 LEFT JOIN webhook_subscriptions s ON s.id = d.subscription_id \
                 WHERE d.id = ?1",
                [delivery_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<i64>>(7)?,
                        row.get::<_, Option<i64>>(8)?,
                    ))
                },
            )
            .optional()
            .ok()
            .flatten()
        };
        let Some((sub_id, project, event, url, payload, attempts, secret, allow_private, enabled)) =
            loaded
        else {
            return;
        };
        let finish = |status: &str, last_status: Option<i64>, last_error: &str, attempts: i64| {
            let conn = state.system_db.lock().expect("system db");
            let _ = conn.execute(
                "UPDATE webhook_deliveries SET status = ?1, attempts = ?2, \
                 last_status = ?3, last_error = ?4, updated_at = unixepoch() \
                 WHERE id = ?5",
                rusqlite::params![status, attempts, last_status, last_error, delivery_id],
            );
        };
        if secret.is_none() || enabled == Some(0) {
            finish("failed", None, "订阅已删除或停用，投递放弃", attempts);
            return;
        }
        let secret = secret.unwrap_or_default();
        let allow_private = allow_private.unwrap_or(0) != 0;
        let attempt = attempts + 1;
        // SSRF re-check before every attempt (DNS may have moved).
        let outcome: Result<u16, String> =
            match jm_headless::validate_outbound_url(&url, allow_private) {
                Err(e) => Err(format!("SSRF 校验拒绝：{e}")),
                Ok(()) => post_webhook(&url, &event, delivery_id, &secret, &payload),
            };
        match outcome {
            Ok(status) if (200..300).contains(&status) => {
                finish("delivered", Some(status as i64), "", attempt);
                crate::logs::emit(
                    state,
                    "info",
                    "webhook",
                    Some(&project),
                    format!("webhook {event} 投递成功（{status}，第 {attempt} 次）"),
                    json!({ "delivery_id": delivery_id, "subscription_id": sub_id, "url": url }),
                );
                return;
            }
            other => {
                let (last_status, last_error) = match &other {
                    Ok(status) => (Some(*status as i64), format!("接收端返回 HTTP {status}")),
                    Err(e) => (None, e.clone()),
                };
                if attempt >= MAX_ATTEMPTS {
                    finish("failed", last_status, &last_error, attempt);
                    crate::logs::emit(
                        state,
                        "error",
                        "webhook",
                        Some(&project),
                        format!(
                            "webhook {event} 投递失败（{MAX_ATTEMPTS} 次重试耗尽）：{last_error}"
                        ),
                        json!({ "delivery_id": delivery_id, "subscription_id": sub_id, "url": url }),
                    );
                    return;
                }
                finish("retrying", last_status, &last_error, attempt);
                let backoff = retry_base_ms()
                    .saturating_mul(1u64 << (attempt - 1).min(6))
                    .min(60_000);
                std::thread::sleep(Duration::from_millis(backoff));
            }
        }
    }
}

fn post_webhook(
    url: &str,
    event: &str,
    delivery_id: &str,
    secret: &str,
    payload: &str,
) -> Result<u16, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into();
    let signature = format!(
        "sha256={}",
        hmac_sha256_hex(secret.as_bytes(), payload.as_bytes())
    );
    let mut resp = agent
        .post(url)
        .header("content-type", "application/json")
        .header("x-jm-event", event)
        .header("x-jm-delivery", delivery_id)
        .header("x-jm-signature", &signature)
        .send(payload)
        .map_err(|e| format!("投递请求失败：{e}"))?;
    let status = resp.status().as_u16();
    // Drain a bounded slice so the connection closes cleanly.
    let _ = resp
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_string();
    Ok(status)
}

fn deliveries_json(state: &AppState, project: &str, limit: i64) -> Value {
    let conn = state.system_db.lock().expect("system db");
    ensure_schema(&conn);
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id, subscription_id, event, url, status, attempts, \
                last_status, last_error, created_at, updated_at \
         FROM webhook_deliveries WHERE project = ?1 \
         ORDER BY created_at DESC, rowid DESC LIMIT ?2",
    ) {
        if let Ok(rows) = stmt.query_map(rusqlite::params![project, limit], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "subscription_id": row.get::<_, String>(1)?,
                "event": row.get::<_, String>(2)?,
                "url": row.get::<_, String>(3)?,
                "status": row.get::<_, String>(4)?,
                "attempts": row.get::<_, i64>(5)?,
                "last_status": row.get::<_, Option<i64>>(6)?,
                "last_error": row.get::<_, String>(7)?,
                "created_at": row.get::<_, i64>(8)?,
                "updated_at": row.get::<_, i64>(9)?,
            }))
        }) {
            out = rows.flatten().collect();
        }
    }
    json!({ "deliveries": out })
}

// ---- data-API handlers (permission `webhooks`, behind data_auth) ----

pub(crate) async fn list(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let subs: Vec<Value> = list_subscriptions(&state, &project)
        .iter()
        .map(|s| s.to_json(false))
        .collect();
    Ok(Json(json!({ "webhooks": subs })))
}

pub(crate) async fn create(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let sub = create_subscription(&state, &project, &req, false)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "webhook": sub.to_json(true) })),
    ))
}

pub(crate) async fn delete_one(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    check_project(&project)?;
    let conn = state.system_db.lock().expect("system db");
    ensure_schema(&conn);
    let n = conn
        .execute(
            "DELETE FROM webhook_subscriptions WHERE project = ?1 AND id = ?2",
            rusqlite::params![project, id],
        )
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    if n == 0 {
        return Err(err(StatusCode::NOT_FOUND, "webhook 订阅不存在"));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn test_one(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let sub = get_subscription(&state, &project, &id)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "webhook 订阅不存在"))?;
    let delivery_id = queue_delivery(
        &state,
        &sub,
        "webhook.test",
        json!({ "message": "jm-daemon webhook 测试投递" }),
    );
    Ok(Json(
        json!({ "delivery_id": delivery_id, "status": "pending" }),
    ))
}

pub(crate) async fn deliveries(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let limit = q
        .get("limit")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(50)
        .clamp(1, 500);
    Ok(Json(deliveries_json(&state, &project, limit)))
}

/// Ad-hoc one-off notification (bitable automation actions):
/// `{url, payload, event?}` delivered through the same signed,
/// retried, SSRF-checked pipeline without a standing subscription.
/// Synchronous wait is bounded: returns after the first attempt's
/// outcome is known via the delivery row poll (max ~12s), so the
/// caller UI can show success/failure like a direct fetch would.
pub(crate) async fn trigger(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    trigger_inner(&state, &project, &req, false).await
}

async fn trigger_inner(
    state: &AppState,
    project: &str,
    req: &Value,
    allow_private_permitted: bool,
) -> ApiResult<Json<Value>> {
    check_project(project)?;
    let url = body_str(req, "url");
    if url.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "url 必填"));
    }
    let allow_private = allow_private_permitted
        && req
            .get("allow_private")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    jm_headless::validate_outbound_url(&url, allow_private).map_err(|e| {
        err(
            StatusCode::BAD_REQUEST,
            &format!("webhook URL 未通过 SSRF 校验：{e}"),
        )
    })?;
    let event = {
        let e = body_str(req, "event");
        if e.is_empty() {
            "automation.trigger".to_string()
        } else {
            e
        }
    };
    // Ephemeral subscription row so the delivery pipeline (retry,
    // log, signature) is identical; secret is per-trigger unless
    // the caller supplies one to verify against.
    let secret = {
        let given = body_str(req, "secret");
        if given.is_empty() {
            format!("whsec_{}", random_hex(24))
        } else {
            given
        }
    };
    let sub = Subscription {
        id: format!("wh-adhoc-{}", &random_hex(6)),
        project: project.to_string(),
        url,
        events: vec![event.clone()],
        secret,
        enabled: true,
        allow_private,
        created_at: now_secs(),
    };
    {
        let conn = state.system_db.lock().expect("system db");
        ensure_schema(&conn);
        let _ = conn.execute(
            "INSERT INTO webhook_subscriptions \
             (id, project, url, events, secret, enabled, allow_private, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7)",
            rusqlite::params![
                sub.id,
                sub.project,
                sub.url,
                serde_json::to_string(&sub.events).unwrap_or_else(|_| "[]".into()),
                sub.secret,
                sub.allow_private as i64,
                sub.created_at
            ],
        );
    }
    let data = req.get("payload").cloned().unwrap_or_else(|| json!({}));
    let delivery_id = queue_delivery(state, &sub, &event, data);
    // Poll for the first attempt to settle (delivered / retrying /
    // failed) so callers get a truthful immediate result; retries
    // continue in the background either way.
    let deadline = std::time::Instant::now() + Duration::from_secs(12);
    loop {
        let row = {
            let conn = state.system_db.lock().expect("system db");
            conn.query_row(
                "SELECT status, attempts, last_status, last_error \
                 FROM webhook_deliveries WHERE id = ?1",
                [&delivery_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .ok()
            .flatten()
        };
        if let Some((status, attempts, last_status, last_error)) = row {
            if attempts >= 1 || status == "delivered" || status == "failed" {
                return Ok(Json(json!({
                    "ok": status == "delivered",
                    "status": last_status,
                    "delivery_id": delivery_id,
                    "delivery_status": status,
                    "attempts": attempts,
                    "message": if status == "delivered" {
                        "投递成功".to_string()
                    } else {
                        format!("首次投递未成功（{last_error}），后台将继续重试")
                    },
                })));
            }
        }
        if std::time::Instant::now() > deadline {
            return Ok(Json(json!({
                "ok": false,
                "status": Value::Null,
                "delivery_id": delivery_id,
                "delivery_status": "pending",
                "message": "投递已排队，后台重试中",
            })));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Blocking ad-hoc trigger for JS functions (`base.webhook.trigger`,
/// permission `webhooks`): same SSRF-checked, signed, retried
/// pipeline as the HTTP trigger, but callable from the synchronous
/// QuickJS sandbox. Waits (bounded) for the first attempt so
/// automation rules can log a truthful result. Private targets are
/// refused exactly like the app-token HTTP path.
pub(crate) fn trigger_blocking(
    state: &AppState,
    project: &str,
    url: &str,
    payload: Value,
    event: &str,
) -> Result<Value, String> {
    if !valid_project_id(project) {
        return Err("invalid project id".into());
    }
    if url.is_empty() {
        return Err("url 必填".into());
    }
    jm_headless::validate_outbound_url(url, false)
        .map_err(|e| format!("webhook URL 未通过 SSRF 校验：{e}"))?;
    let event = if event.is_empty() {
        "automation.trigger".to_string()
    } else {
        event.to_string()
    };
    let sub = Subscription {
        id: format!("wh-adhoc-{}", &random_hex(6)),
        project: project.to_string(),
        url: url.to_string(),
        events: vec![event.clone()],
        secret: format!("whsec_{}", random_hex(24)),
        enabled: true,
        allow_private: false,
        created_at: now_secs(),
    };
    {
        let conn = state.system_db.lock().expect("system db");
        ensure_schema(&conn);
        let _ = conn.execute(
            "INSERT INTO webhook_subscriptions \
             (id, project, url, events, secret, enabled, allow_private, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 1, 0, ?6)",
            rusqlite::params![
                sub.id,
                sub.project,
                sub.url,
                serde_json::to_string(&sub.events).unwrap_or_else(|_| "[]".into()),
                sub.secret,
                sub.created_at
            ],
        );
    }
    let delivery_id = queue_delivery(state, &sub, &event, payload);
    let deadline = std::time::Instant::now() + Duration::from_secs(12);
    loop {
        let row = {
            let conn = state.system_db.lock().expect("system db");
            conn.query_row(
                "SELECT status, attempts, last_status, last_error \
                 FROM webhook_deliveries WHERE id = ?1",
                [&delivery_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .ok()
            .flatten()
        };
        if let Some((status, attempts, last_status, last_error)) = row {
            if attempts >= 1 || status == "delivered" || status == "failed" {
                return Ok(json!({
                    "ok": status == "delivered",
                    "status": last_status,
                    "delivery_id": delivery_id,
                    "delivery_status": status,
                    "attempts": attempts,
                    "message": if status == "delivered" {
                        "投递成功".to_string()
                    } else {
                        format!("首次投递未成功（{last_error}），后台将继续重试")
                    },
                }));
            }
        }
        if std::time::Instant::now() > deadline {
            return Ok(json!({
                "ok": false,
                "status": Value::Null,
                "delivery_id": delivery_id,
                "delivery_status": "pending",
                "message": "投递已排队，后台重试中",
            }));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---- Console handlers (allow_private permitted) ----

pub(crate) async fn console_list(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    list(State(state), Path(project)).await
}

pub(crate) async fn console_create(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let sub = create_subscription(&state, &project, &req, true)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "webhook": sub.to_json(true) })),
    ))
}

pub(crate) async fn console_delete(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    delete_one(State(state), Path((project, id))).await
}

pub(crate) async fn console_test(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    test_one(State(state), Path((project, id))).await
}

pub(crate) async fn console_deliveries(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    deliveries(State(state), Path(project), Query(q)).await
}

pub(crate) async fn console_trigger(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    trigger_inner(&state, &project, &req, true).await
}

// ---------------------------------------------------------------------------
// Email (SMTP)
// ---------------------------------------------------------------------------

pub(crate) struct SmtpConfig {
    host: String,
    port: u16,
    /// "none" | "starttls" | "tls"
    security: String,
    username: String,
    password: String,
    from: String,
    timeout_secs: u64,
}

fn env_first(names: &[&str]) -> Option<String> {
    names
        .iter()
        .filter_map(|n| std::env::var(n).ok())
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
}

/// SMTP config: `<data-dir>/smtp.json` first, `JM_SMTP_*` env wins
/// (same shape as the AI gateway config). Read per send so Console
/// edits take effect without a restart.
pub(crate) fn load_smtp_config(data_dir: &std::path::Path) -> Option<SmtpConfig> {
    let mut host = String::new();
    let mut port: u16 = 587;
    let mut security = "starttls".to_string();
    let mut username = String::new();
    let mut password = String::new();
    let mut from = String::new();
    let mut timeout_secs: u64 = 20;
    if let Ok(raw) = std::fs::read_to_string(data_dir.join("smtp.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            let get = |k: &str| {
                v.get(k)
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            };
            host = get("host");
            if let Some(p) = v.get("port").and_then(|x| x.as_u64()) {
                port = p as u16;
            }
            let sec = get("security");
            if !sec.is_empty() {
                security = sec;
            }
            username = get("username");
            password = get("password");
            from = get("from");
            if let Some(t) = v.get("timeout_secs").and_then(|x| x.as_u64()) {
                timeout_secs = t;
            }
        }
    }
    if let Some(v) = env_first(&["JM_SMTP_HOST"]) {
        host = v;
    }
    if let Some(v) = env_first(&["JM_SMTP_PORT"]).and_then(|v| v.parse::<u16>().ok()) {
        port = v;
    }
    if let Some(v) = env_first(&["JM_SMTP_SECURITY"]) {
        security = v;
    }
    if let Some(v) = env_first(&["JM_SMTP_USERNAME"]) {
        username = v;
    }
    if let Some(v) = env_first(&["JM_SMTP_PASSWORD"]) {
        password = v;
    }
    if let Some(v) = env_first(&["JM_SMTP_FROM"]) {
        from = v;
    }
    if host.is_empty() || from.is_empty() || !from.contains('@') {
        return None;
    }
    if !matches!(security.as_str(), "none" | "starttls" | "tls") {
        return None;
    }
    Some(SmtpConfig {
        host,
        port,
        security,
        username,
        password,
        from,
        timeout_secs: timeout_secs.clamp(5, 120),
    })
}

pub(crate) const MAIL_NOT_CONFIGURED: &str = "邮件未配置：请在 Console「消息」页填写 SMTP（host/port/发件人），或设置 JM_SMTP_HOST/JM_SMTP_FROM 等环境变量";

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

/// `{{var}}` template fill. A placeholder with no matching var is
/// an error naming the variable — never a silently blank mail.
pub(crate) fn render_template(template: &str, vars: &Value) -> Result<String, String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            return Err("模板占位符 {{ 未闭合".into());
        };
        let name = after[..end].trim();
        let value = vars
            .get(name)
            .ok_or_else(|| format!("模板变量 {{{{{name}}}}} 未提供（vars 里缺 {name}）"))?;
        match value {
            Value::String(s) => out.push_str(s),
            Value::Number(n) => out.push_str(&n.to_string()),
            Value::Bool(b) => out.push_str(&b.to_string()),
            other => out.push_str(&other.to_string()),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn valid_email(s: &str) -> bool {
    let s = s.trim();
    !s.is_empty()
        && s.len() <= 254
        && !s
            .contains(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '\r' || c == '\n')
        && s.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty() && domain.contains('.') && !domain.starts_with('.')
        })
}

pub(crate) struct MailRequest {
    pub to: Vec<String>,
    pub subject: String,
    pub text: String,
    pub html: String,
}

pub(crate) fn parse_mail_request(req: &Value) -> Result<MailRequest, String> {
    let vars = req.get("vars").cloned().unwrap_or_else(|| json!({}));
    let to: Vec<String> = match req.get("to") {
        Some(Value::String(s)) => vec![s.trim().to_string()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .collect(),
        _ => Vec::new(),
    };
    if to.is_empty() || to.len() > 20 {
        return Err("to 必填（邮箱字符串或数组，最多 20 个收件人）".into());
    }
    for addr in &to {
        if !valid_email(addr) {
            return Err(format!("收件人邮箱不合法：{addr}"));
        }
    }
    let subject_raw = body_str(req, "subject");
    if subject_raw.is_empty() {
        return Err("subject 必填".into());
    }
    let text_raw = req
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let html_raw = req
        .get("html")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if text_raw.is_empty() && html_raw.is_empty() {
        return Err("text 与 html 至少提供一个".into());
    }
    Ok(MailRequest {
        to,
        subject: render_template(&subject_raw, &vars)?,
        text: render_template(&text_raw, &vars)?,
        html: render_template(&html_raw, &vars)?,
    })
}

fn header_encode(s: &str) -> String {
    if s.is_ascii() && !s.contains('\r') && !s.contains('\n') {
        s.to_string()
    } else {
        format!("=?UTF-8?B?{}?=", base64_encode(s.as_bytes()))
    }
}

fn build_message(cfg: &SmtpConfig, mail: &MailRequest) -> String {
    let boundary = format!("jm-{}", &random_hex(12));
    let mut msg = String::new();
    msg.push_str(&format!("From: {}\r\n", cfg.from));
    msg.push_str(&format!("To: {}\r\n", mail.to.join(", ")));
    msg.push_str(&format!("Subject: {}\r\n", header_encode(&mail.subject)));
    msg.push_str("MIME-Version: 1.0\r\n");
    let encode_body = |body: &str| -> String {
        // Dot-stuffing happens at the SMTP layer; here just
        // normalize newlines to CRLF.
        body.replace("\r\n", "\n").replace('\n', "\r\n")
    };
    if !mail.text.is_empty() && !mail.html.is_empty() {
        msg.push_str(&format!(
            "Content-Type: multipart/alternative; boundary=\"{boundary}\"\r\n\r\n"
        ));
        msg.push_str(&format!(
            "--{boundary}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n",
            encode_body(&mail.text)
        ));
        msg.push_str(&format!(
            "--{boundary}\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{}\r\n",
            encode_body(&mail.html)
        ));
        msg.push_str(&format!("--{boundary}--\r\n"));
    } else if !mail.html.is_empty() {
        msg.push_str("Content-Type: text/html; charset=utf-8\r\n\r\n");
        msg.push_str(&encode_body(&mail.html));
        msg.push_str("\r\n");
    } else {
        msg.push_str("Content-Type: text/plain; charset=utf-8\r\n\r\n");
        msg.push_str(&encode_body(&mail.text));
        msg.push_str("\r\n");
    }
    msg
}

/// Minimal SMTP client over a boxed stream (plain or rustls).
struct SmtpConn {
    stream: Box<dyn ReadWrite>,
    buf: Vec<u8>,
}

trait ReadWrite: Read + Write + Send {}
impl<T: Read + Write + Send> ReadWrite for T {}

impl SmtpConn {
    fn read_reply(&mut self) -> Result<(u16, String), String> {
        // Replies may be multi-line: "250-...\r\n250 ...\r\n".
        loop {
            let line = self.read_line()?;
            if line.len() < 4 {
                return Err(format!("SMTP 响应异常：{line:?}"));
            }
            let code: u16 = line[..3]
                .parse()
                .map_err(|_| format!("SMTP 响应异常：{line:?}"))?;
            if line.as_bytes().get(3) == Some(&b'-') {
                continue;
            }
            return Ok((code, line));
        }
    }
    fn read_line(&mut self) -> Result<String, String> {
        loop {
            if let Some(pos) = self.buf.windows(2).position(|w| w == b"\r\n") {
                let line: Vec<u8> = self.buf.drain(..pos + 2).collect();
                return Ok(String::from_utf8_lossy(&line[..line.len() - 2]).to_string());
            }
            let mut chunk = [0u8; 1024];
            let n = self
                .stream
                .read(&mut chunk)
                .map_err(|e| format!("SMTP 读取失败：{e}"))?;
            if n == 0 {
                return Err("SMTP 连接被服务器关闭".into());
            }
            self.buf.extend_from_slice(&chunk[..n]);
            if self.buf.len() > 64 * 1024 {
                return Err("SMTP 响应过长".into());
            }
        }
    }
    fn cmd(&mut self, cmd: &str, expect: &[u16]) -> Result<String, String> {
        self.stream
            .write_all(format!("{cmd}\r\n").as_bytes())
            .map_err(|e| format!("SMTP 发送失败：{e}"))?;
        let (code, line) = self.read_reply()?;
        if expect.contains(&code) {
            Ok(line)
        } else {
            Err(format!("SMTP 服务器拒绝（{code}）：{line}"))
        }
    }
}

fn tls_wrap(tcp: std::net::TcpStream, host: &str) -> Result<Box<dyn ReadWrite>, String> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    // ring provider: same stack ureq already links. rustls marks
    // it deprecated only for lacking post-quantum kx, which SMTP
    // submission does not need.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("SMTP TLS 初始化失败：{e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| format!("SMTP host 不是合法 TLS 域名：{host}"))?;
    let conn = rustls::ClientConnection::new(std::sync::Arc::new(config), server_name)
        .map_err(|e| format!("SMTP TLS 初始化失败：{e}"))?;
    Ok(Box::new(rustls::StreamOwned::new(conn, tcp)))
}

pub(crate) fn smtp_send(cfg: &SmtpConfig, mail: &MailRequest) -> Result<(), String> {
    use std::net::ToSocketAddrs;
    let addr = (cfg.host.as_str(), cfg.port)
        .to_socket_addrs()
        .map_err(|e| format!("SMTP host 解析失败 {}:{}：{e}", cfg.host, cfg.port))?
        .next()
        .ok_or_else(|| format!("SMTP host 解析为空：{}", cfg.host))?;
    let tcp = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(cfg.timeout_secs))
        .map_err(|e| format!("SMTP 连接失败 {}:{}：{e}", cfg.host, cfg.port))?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(cfg.timeout_secs)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(cfg.timeout_secs)));

    if cfg.security == "tls" {
        let mut conn = SmtpConn {
            stream: tls_wrap(tcp, &cfg.host)?,
            buf: Vec::new(),
        };
        smtp_greet(&mut conn)?;
        return smtp_session(&mut conn, cfg, mail);
    }
    // Plain or STARTTLS: talk on a clone of the socket first so
    // the original handle remains available to wrap in TLS after
    // the STARTTLS command (try_clone shares the connection;
    // dropping the clone does not close it).
    let plain = tcp
        .try_clone()
        .map_err(|e| format!("SMTP socket clone 失败：{e}"))?;
    let mut conn = SmtpConn {
        stream: Box::new(plain),
        buf: Vec::new(),
    };
    smtp_greet(&mut conn)?;
    if cfg.security == "starttls" {
        conn.cmd("STARTTLS", &[220])?;
        if !conn.buf.is_empty() {
            return Err("SMTP STARTTLS 前收到多余数据，拒绝升级".into());
        }
        drop(conn);
        let mut conn = SmtpConn {
            stream: tls_wrap(tcp, &cfg.host)?,
            buf: Vec::new(),
        };
        conn.cmd("EHLO jm-daemon", &[250])?;
        return smtp_session(&mut conn, cfg, mail);
    }
    smtp_session(&mut conn, cfg, mail)
}

fn smtp_greet(conn: &mut SmtpConn) -> Result<(), String> {
    let (code, line) = conn.read_reply()?;
    if code != 220 {
        return Err(format!("SMTP 服务器未就绪（{code}）：{line}"));
    }
    conn.cmd("EHLO jm-daemon", &[250])?;
    Ok(())
}

fn smtp_session(conn: &mut SmtpConn, cfg: &SmtpConfig, mail: &MailRequest) -> Result<(), String> {
    if !cfg.username.is_empty() {
        // AUTH PLAIN first; fall back to LOGIN on refusal.
        let plain = base64_encode(format!("\0{}\0{}", cfg.username, cfg.password).as_bytes());
        if conn.cmd(&format!("AUTH PLAIN {plain}"), &[235]).is_err() {
            conn.cmd("AUTH LOGIN", &[334])?;
            conn.cmd(&base64_encode(cfg.username.as_bytes()), &[334])?;
            conn.cmd(&base64_encode(cfg.password.as_bytes()), &[235])?;
        }
    }
    conn.cmd(&format!("MAIL FROM:<{}>", cfg.from), &[250])?;
    for to in &mail.to {
        conn.cmd(&format!("RCPT TO:<{to}>"), &[250, 251])?;
    }
    conn.cmd("DATA", &[354])?;
    let message = build_message(cfg, mail);
    // Dot-stuff lines starting with '.' and terminate with <CRLF>.<CRLF>.
    let stuffed = message.replace("\r\n.", "\r\n..");
    let payload = if stuffed.ends_with("\r\n") {
        format!("{stuffed}.\r\n")
    } else {
        format!("{stuffed}\r\n.\r\n")
    };
    conn.stream
        .write_all(payload.as_bytes())
        .map_err(|e| format!("SMTP 发送失败：{e}"))?;
    let (code, line) = conn.read_reply()?;
    if code != 250 {
        return Err(format!("SMTP 服务器拒绝邮件（{code}）：{line}"));
    }
    let _ = conn.cmd("QUIT", &[221]);
    Ok(())
}

/// Send + log + rate-limit. Shared by the data API, JS functions
/// and the Console test button.
pub(crate) fn send_mail_logged(
    state: &AppState,
    project: &str,
    mail: &MailRequest,
) -> Result<String, (StatusCode, String, Option<&'static str>)> {
    let Some(cfg) = load_smtp_config(&state.data_dir) else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            MAIL_NOT_CONFIGURED.to_string(),
            Some("mail_not_configured"),
        ));
    };
    {
        let conn = state.system_db.lock().expect("system db");
        ensure_schema(&conn);
        let sent: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mail_logs WHERE project = ?1 \
                 AND status = 'sent' AND created_at > unixepoch() - 3600",
                [project],
                |row| row.get(0),
            )
            .unwrap_or(0);
        if sent >= MAIL_RATE_PER_HOUR {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                format!(
                    "邮件发送限速：项目 {project} 近 1 小时已发 {sent} 封（上限 {MAIL_RATE_PER_HOUR}）"
                ),
                Some("mail_rate_limited"),
            ));
        }
    }
    let id = format!("mail-{}", &random_hex(8));
    let result = smtp_send(&cfg, mail);
    let (status, error) = match &result {
        Ok(()) => ("sent", String::new()),
        Err(e) => ("failed", e.clone()),
    };
    {
        let conn = state.system_db.lock().expect("system db");
        ensure_schema(&conn);
        let _ = conn.execute(
            "INSERT INTO mail_logs (id, project, to_addr, subject, status, error) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![id, project, mail.to.join(","), mail.subject, status, error],
        );
        let _ = conn.execute(
            "DELETE FROM mail_logs WHERE project = ?1 AND id NOT IN \
             (SELECT id FROM mail_logs WHERE project = ?1 \
              ORDER BY created_at DESC, rowid DESC LIMIT 500)",
            [project],
        );
    }
    crate::logs::emit(
        state,
        if result.is_ok() { "info" } else { "error" },
        "mail",
        Some(project),
        if result.is_ok() {
            format!("邮件已发送 -> {}", mail.to.join(", "))
        } else {
            format!("邮件发送失败 -> {}：{error}", mail.to.join(", "))
        },
        json!({ "mail_id": id, "subject": mail.subject }),
    );
    match result {
        Ok(()) => Ok(id),
        Err(e) => Err((StatusCode::BAD_GATEWAY, e, Some("mail_send_failed"))),
    }
}

// ---- mail handlers ----

pub(crate) async fn mail_send(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let mail = parse_mail_request(&req).map_err(|e| err(StatusCode::BAD_REQUEST, &e))?;
    let state2 = state.clone();
    let project2 = project.clone();
    let result = tokio::task::spawn_blocking(move || send_mail_logged(&state2, &project2, &mail))
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    match result {
        Ok(id) => Ok(Json(json!({ "ok": true, "id": id, "status": "sent" }))),
        Err((status, msg, code)) => Err(match code {
            Some(code) => err_code(status, &msg, code),
            None => err(status, &msg),
        }),
    }
}

pub(crate) async fn mail_status(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    Ok(Json(match load_smtp_config(&state.data_dir) {
        Some(cfg) => json!({
            "configured": true,
            "host": cfg.host,
            "port": cfg.port,
            "security": cfg.security,
            "from": cfg.from,
        }),
        None => json!({ "configured": false, "hint": MAIL_NOT_CONFIGURED }),
    }))
}

fn mail_logs_json(state: &AppState, project: &str, limit: i64) -> Value {
    let conn = state.system_db.lock().expect("system db");
    ensure_schema(&conn);
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id, to_addr, subject, status, error, created_at \
         FROM mail_logs WHERE project = ?1 \
         ORDER BY created_at DESC, rowid DESC LIMIT ?2",
    ) {
        if let Ok(rows) = stmt.query_map(rusqlite::params![project, limit], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "to": row.get::<_, String>(1)?,
                "subject": row.get::<_, String>(2)?,
                "status": row.get::<_, String>(3)?,
                "error": row.get::<_, String>(4)?,
                "created_at": row.get::<_, i64>(5)?,
            }))
        }) {
            out = rows.flatten().collect();
        }
    }
    json!({ "logs": out })
}

pub(crate) async fn mail_logs(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let limit = q
        .get("limit")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(50)
        .clamp(1, 500);
    Ok(Json(mail_logs_json(&state, &project, limit)))
}

// ---- Console SMTP config ----

pub(crate) async fn console_smtp_config_get(State(state): State<AppState>) -> Json<Value> {
    let env_override = env_first(&["JM_SMTP_HOST"]).is_some();
    Json(match load_smtp_config(&state.data_dir) {
        Some(cfg) => json!({
            "configured": true,
            "host": cfg.host,
            "port": cfg.port,
            "security": cfg.security,
            "username": cfg.username,
            "has_password": !cfg.password.is_empty(),
            "from": cfg.from,
            "env_override": env_override,
        }),
        None => json!({ "configured": false, "env_override": env_override }),
    })
}

pub(crate) async fn console_smtp_config_save(
    State(state): State<AppState>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    let host = body_str(&req, "host");
    let from = body_str(&req, "from");
    let security = {
        let s = body_str(&req, "security");
        if s.is_empty() {
            "starttls".to_string()
        } else {
            s
        }
    };
    if !matches!(security.as_str(), "none" | "starttls" | "tls") {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "security 只能是 none / starttls / tls",
        ));
    }
    if host.is_empty() || !valid_email(&from) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "host 与合法的发件人邮箱 from 必填",
        ));
    }
    let port = req
        .get("port")
        .and_then(|v| v.as_u64())
        .unwrap_or(587)
        .clamp(1, 65535);
    // Empty password keeps the stored one (never echoed back).
    let password = {
        let given = req
            .get("password")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if given.is_empty() {
            load_smtp_config(&state.data_dir)
                .map(|c| c.password)
                .unwrap_or_default()
        } else {
            given
        }
    };
    let doc = json!({
        "host": host,
        "port": port,
        "security": security,
        "username": body_str(&req, "username"),
        "password": password,
        "from": from,
    });
    let path = state.data_dir.join("smtp.json");
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&doc).unwrap_or_default(),
    )
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(Json(json!({ "ok": true, "configured": true })))
}

pub(crate) async fn console_mail_test(
    State(state): State<AppState>,
    Json(req): Json<Value>,
) -> ApiResult<Json<Value>> {
    let to = body_str(&req, "to");
    if !valid_email(&to) {
        return Err(err(StatusCode::BAD_REQUEST, "请填写合法的测试收件邮箱"));
    }
    let mail = MailRequest {
        to: vec![to],
        subject: "jm-daemon SMTP 测试邮件".into(),
        text: "这是一封来自 jm-daemon Console 的 SMTP 测试邮件。收到说明邮件发送配置可用。".into(),
        html: String::new(),
    };
    let state2 = state.clone();
    let result = tokio::task::spawn_blocking(move || send_mail_logged(&state2, "console", &mail))
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    match result {
        Ok(id) => Ok(Json(json!({ "ok": true, "id": id }))),
        Err((status, msg, code)) => Err(match code {
            Some(code) => err_code(status, &msg, code),
            None => err(status, &msg),
        }),
    }
}

pub(crate) async fn console_mail_logs(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    mail_logs(State(state), Path(project), Query(q)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_rfc4231_vector() {
        // RFC 4231 test case 2.
        assert_eq!(
            hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // RFC 4231 test case 1.
        assert_eq!(
            hmac_sha256_hex(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn event_wildcards() {
        let sub = Subscription {
            id: "wh-1".into(),
            project: "p".into(),
            url: "https://example.com/hook".into(),
            events: vec!["document.*".into(), "task.failed".into()],
            secret: "s".into(),
            enabled: true,
            allow_private: false,
            created_at: 0,
        };
        assert!(sub.wants("document.created"));
        assert!(sub.wants("task.failed"));
        assert!(!sub.wants("task.succeeded"));
        assert!(!sub.wants("kv.set"));
    }

    #[test]
    fn template_vars() {
        let vars = json!({ "name": "张三", "count": 3 });
        assert_eq!(
            render_template("你好 {{name}}，共 {{ count }} 条", &vars).unwrap(),
            "你好 张三，共 3 条"
        );
        assert!(render_template("{{missing}}", &vars).is_err());
        assert!(render_template("{{unclosed", &vars).is_err());
        assert_eq!(render_template("无占位符", &vars).unwrap(), "无占位符");
    }

    #[test]
    fn base64_and_email_validation() {
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(base64_encode(b"hi"), "aGk=");
        assert!(valid_email("a@example.com"));
        assert!(!valid_email("a@example"));
        assert!(!valid_email("a b@example.com"));
        assert!(!valid_email("<a@example.com>"));
    }

    #[test]
    fn mail_request_validation() {
        assert!(
            parse_mail_request(&json!({
                "to": "a@example.com", "subject": "s", "text": "t"
            }))
            .is_ok()
        );
        assert!(
            parse_mail_request(&json!({
                "to": "bad", "subject": "s", "text": "t"
            }))
            .is_err()
        );
        assert!(
            parse_mail_request(&json!({
                "to": "a@example.com", "subject": "s"
            }))
            .is_err()
        );
        let m = parse_mail_request(&json!({
            "to": ["a@example.com", "b@example.com"],
            "subject": "你好 {{name}}", "html": "<p>{{name}}</p>",
            "vars": { "name": "李四" }
        }))
        .unwrap();
        assert_eq!(m.subject, "你好 李四");
        assert_eq!(m.to.len(), 2);
    }
}
