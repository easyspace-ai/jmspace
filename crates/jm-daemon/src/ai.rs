//! AI gateway extras: named model profiles, usage accounting,
//! and true SSE streaming (`POST /api/ai/chat/stream`).
//!
//! Profiles live in `<data-dir>/ai.json` next to the legacy
//! top-level config (which is the profile named "default"):
//! ```json
//! {"base_url": "...", "model": "...", "api_key": "...",
//!  "default_profile": "cheap",
//!  "profiles": [{"name": "cheap", "base_url": "...",
//!                "model": "...", "api_key": "..."}]}
//! ```
//! `JM_AI_*` env vars override the "default" profile only.
//! Apps pick a profile per call (`profile` in the chat request);
//! the default profile is allowed by the `ai.chat` permission
//! alone, any other profile must be listed in the app manifest's
//! `ai_profiles` (master token / Console may use any).
//!
//! Every gateway call (streaming or not, success or failure)
//! lands one row in the `ai_usage` table in system.db: caller
//! project/app, profile/model, latency, ok/error, and token
//! counts — the upstream `usage` object when the provider
//! returns one, otherwise a chars/4 estimate flagged as such.
//! The Console AI page aggregates the last 7 days from it.
//!
//! Streaming forwards the upstream OpenAI-compatible SSE
//! incrementally: `event: start`, then `event: delta` per token
//! chunk, then `event: done` (full text + usage) or
//! `event: error`. The upstream call runs on a blocking thread
//! feeding a bounded channel; when the client disconnects the
//! channel closes, the thread stops reading and drops the
//! upstream response, which cancels the generation upstream.

use crate::{AI_NOT_CONFIGURED, AiConfig, AppState, err, validate_ai_chat};
use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Extension, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_core::Stream;
use jm_contracts::{AiChatRequest, ApiError};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::mpsc;

/// Who is calling the gateway, injected by `ai_auth` for usage
/// attribution and profile permission checks.
#[derive(Clone, Debug)]
pub(crate) enum AiCaller {
    Master,
    App {
        id: String,
        ai_profiles: Vec<String>,
    },
    ApiKey {
        project: String,
    },
    /// `--no-auth` dev mode.
    Anonymous,
}

impl AiCaller {
    pub(crate) fn project(&self) -> &str {
        match self {
            AiCaller::App { id, .. } => id,
            AiCaller::ApiKey { project } => project,
            _ => "",
        }
    }
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            AiCaller::Master => "master",
            AiCaller::App { .. } => "app",
            AiCaller::ApiKey { .. } => "api_key",
            AiCaller::Anonymous => "anonymous",
        }
    }
    fn may_use(&self, profile: &str, default_profile: &str) -> bool {
        match self {
            AiCaller::Master | AiCaller::Anonymous => true,
            AiCaller::App { ai_profiles, .. } => {
                profile == default_profile || ai_profiles.iter().any(|p| p == profile)
            }
            // API keys are machine credentials scoped by project;
            // profile selection is not part of their scope, so
            // they stay on the default profile.
            AiCaller::ApiKey { .. } => profile == default_profile,
        }
    }
}

/// One resolved model profile.
pub(crate) struct AiProfile {
    pub(crate) name: String,
    pub(crate) cfg: AiConfig,
}

fn valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// All configured profiles + the default profile name. The
/// legacy top-level config (with env override) is profile
/// "default"; `profiles[]` entries add named ones. Entries with
/// a bad name or missing base_url/model are skipped. Read per
/// request like the rest of the gateway config.
pub(crate) fn load_profiles(data_dir: &std::path::Path) -> (Vec<AiProfile>, String) {
    let mut out: Vec<AiProfile> = Vec::new();
    if let Some(cfg) = crate::load_ai_config(data_dir) {
        out.push(AiProfile {
            name: "default".into(),
            cfg,
        });
    }
    let mut default_profile = "default".to_string();
    if let Ok(raw) = std::fs::read_to_string(data_dir.join("ai.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(d) = v.get("default_profile").and_then(|x| x.as_str()) {
                if valid_profile_name(d.trim()) {
                    default_profile = d.trim().to_string();
                }
            }
            if let Some(list) = v.get("profiles").and_then(|x| x.as_array()) {
                for entry in list {
                    let get = |k: &str| {
                        entry
                            .get(k)
                            .and_then(|x| x.as_str())
                            .unwrap_or_default()
                            .trim()
                            .to_string()
                    };
                    let name = get("name");
                    let base_url = get("base_url").trim_end_matches('/').to_string();
                    let model = get("model");
                    if !valid_profile_name(&name)
                        || name == "default"
                        || out.iter().any(|p| p.name == name)
                        || model.is_empty()
                        || !(base_url.starts_with("http://") || base_url.starts_with("https://"))
                    {
                        continue;
                    }
                    let timeout_secs = entry
                        .get("timeout_secs")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(60)
                        .clamp(5, 600);
                    out.push(AiProfile {
                        name,
                        cfg: AiConfig {
                            base_url,
                            model,
                            api_key: get("api_key"),
                            timeout_secs,
                        },
                    });
                }
            }
        }
    }
    if !out.iter().any(|p| p.name == default_profile) {
        default_profile = out
            .first()
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "default".into());
    }
    (out, default_profile)
}

/// Resolve the profile for one call, enforcing the caller's
/// profile permission. `None` requested = the default profile.
pub(crate) fn resolve_profile(
    state: &AppState,
    caller: &AiCaller,
    requested: Option<&str>,
) -> Result<AiProfile, (StatusCode, Json<ApiError>)> {
    let (profiles, default_profile) = load_profiles(&state.data_dir);
    if profiles.is_empty() {
        return Err(err(StatusCode::SERVICE_UNAVAILABLE, AI_NOT_CONFIGURED));
    }
    let want = requested
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&default_profile);
    if !caller.may_use(want, &default_profile) {
        return Err(err(
            StatusCode::FORBIDDEN,
            &format!(
                "AI profile「{want}」未在 APP manifest 的 ai_profiles 中声明，只能使用默认 profile「{default_profile}」"
            ),
        ));
    }
    profiles
        .into_iter()
        .find(|p| p.name == want)
        .ok_or_else(|| {
            err(
                StatusCode::BAD_REQUEST,
                &format!("AI profile「{want}」不存在，请在 Console AI 页配置"),
            )
        })
}

// ---------------------------------------------------------------------------
// Usage accounting
// ---------------------------------------------------------------------------

#[derive(Default, Clone, Copy)]
pub(crate) struct TokenUsage {
    pub(crate) prompt: i64,
    pub(crate) completion: i64,
    pub(crate) from_upstream: bool,
}

impl TokenUsage {
    pub(crate) fn total(&self) -> i64 {
        self.prompt + self.completion
    }
    fn to_json(&self) -> Value {
        json!({
            "prompt_tokens": self.prompt,
            "completion_tokens": self.completion,
            "total_tokens": self.total(),
            "source": if self.from_upstream { "upstream" } else { "estimate" },
        })
    }
}

/// Rough token estimate when the provider returns no usage:
/// ~4 chars/token (CJK text undercounts; flagged "estimate").
pub(crate) fn estimate_tokens(text: &str) -> i64 {
    ((text.chars().count() as i64) + 3) / 4
}

pub(crate) fn usage_from_upstream(v: &Value) -> Option<TokenUsage> {
    let u = v.get("usage")?;
    let prompt = u.get("prompt_tokens").and_then(|x| x.as_i64())?;
    let completion = u
        .get("completion_tokens")
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    Some(TokenUsage {
        prompt,
        completion,
        from_upstream: true,
    })
}

pub(crate) struct UsageRecord<'a> {
    pub(crate) caller: &'a AiCaller,
    pub(crate) profile: &'a str,
    pub(crate) model: &'a str,
    pub(crate) stream: bool,
    pub(crate) ok: bool,
    pub(crate) error: &'a str,
    pub(crate) usage: TokenUsage,
    pub(crate) latency_ms: i64,
}

fn ensure_usage_table(conn: &rusqlite::Connection) {
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ai_usage (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts_ms INTEGER NOT NULL,
            project TEXT NOT NULL DEFAULT '',
            caller_kind TEXT NOT NULL DEFAULT '',
            profile TEXT NOT NULL DEFAULT '',
            model TEXT NOT NULL DEFAULT '',
            stream INTEGER NOT NULL DEFAULT 0,
            ok INTEGER NOT NULL DEFAULT 0,
            error TEXT NOT NULL DEFAULT '',
            prompt_tokens INTEGER NOT NULL DEFAULT 0,
            completion_tokens INTEGER NOT NULL DEFAULT 0,
            usage_source TEXT NOT NULL DEFAULT 'estimate',
            latency_ms INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_ai_usage_ts ON ai_usage(ts_ms);
        CREATE INDEX IF NOT EXISTS idx_ai_usage_project ON ai_usage(project, ts_ms);",
    );
}

/// Record one gateway call. Best-effort: accounting must never
/// fail the call itself. Rows older than 90 days are pruned.
pub(crate) fn record_usage(state: &AppState, rec: &UsageRecord) {
    let Ok(db) = state.system_db.lock() else {
        return;
    };
    ensure_usage_table(&db);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let _ = db.execute(
        "INSERT INTO ai_usage (ts_ms, project, caller_kind, profile, model, stream, ok, error,
                               prompt_tokens, completion_tokens, usage_source, latency_ms)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        rusqlite::params![
            now_ms,
            rec.caller.project(),
            rec.caller.kind(),
            rec.profile,
            rec.model,
            rec.stream as i64,
            rec.ok as i64,
            rec.error.chars().take(300).collect::<String>(),
            rec.usage.prompt,
            rec.usage.completion,
            if rec.usage.from_upstream {
                "upstream"
            } else {
                "estimate"
            },
            rec.latency_ms,
        ],
    );
    let _ = db.execute(
        "DELETE FROM ai_usage WHERE ts_ms < ?1",
        [now_ms - 90 * 86_400_000],
    );
}

/// `GET /api/console/ai/usage` (Console session): totals, per
/// project / per profile breakdown, and a 7-day daily series.
pub(crate) async fn usage_summary(State(state): State<AppState>) -> Json<Value> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let since = now_ms - 7 * 86_400_000;
    let db = state.system_db.lock().expect("system db");
    ensure_usage_table(&db);
    let agg = |sql: &str| -> Vec<Value> {
        let Ok(mut stmt) = db.prepare(sql) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([since], |row| {
            Ok(json!({
                "key": row.get::<_, String>(0)?,
                "calls": row.get::<_, i64>(1)?,
                "ok_calls": row.get::<_, i64>(2)?,
                "prompt_tokens": row.get::<_, i64>(3)?,
                "completion_tokens": row.get::<_, i64>(4)?,
                "avg_latency_ms": row.get::<_, f64>(5)? as i64,
            }))
        }) else {
            return Vec::new();
        };
        rows.filter_map(|r| r.ok()).collect()
    };
    let cols = "COUNT(*), COALESCE(SUM(ok),0), COALESCE(SUM(prompt_tokens),0), \
                COALESCE(SUM(completion_tokens),0), COALESCE(AVG(latency_ms),0)";
    let totals = agg(&format!(
        "SELECT 'all', {cols} FROM ai_usage WHERE ts_ms >= ?1"
    ))
    .into_iter()
    .next()
    .unwrap_or_else(|| json!({"key":"all","calls":0,"ok_calls":0,"prompt_tokens":0,"completion_tokens":0,"avg_latency_ms":0}));
    let by_project = agg(&format!(
        "SELECT CASE WHEN project='' THEN '(master)' ELSE project END, {cols} \
         FROM ai_usage WHERE ts_ms >= ?1 GROUP BY project ORDER BY COUNT(*) DESC LIMIT 50"
    ));
    let by_profile = agg(&format!(
        "SELECT profile || ' · ' || model, {cols} \
         FROM ai_usage WHERE ts_ms >= ?1 GROUP BY profile, model ORDER BY COUNT(*) DESC LIMIT 50"
    ));
    // Daily series, oldest first, zero-filled by the client.
    let mut days: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT CAST(ts_ms / 86400000 AS INTEGER) AS day, COUNT(*), COALESCE(SUM(ok),0), \
                COALESCE(SUM(prompt_tokens + completion_tokens),0) \
         FROM ai_usage WHERE ts_ms >= ?1 GROUP BY day ORDER BY day",
    ) {
        if let Ok(rows) = stmt.query_map([since], |row| {
            Ok(json!({
                "day": row.get::<_, i64>(0)?,
                "calls": row.get::<_, i64>(1)?,
                "ok_calls": row.get::<_, i64>(2)?,
                "total_tokens": row.get::<_, i64>(3)?,
            }))
        }) {
            days = rows.filter_map(|r| r.ok()).collect();
        }
    }
    Json(json!({
        "window_days": 7,
        "totals": totals,
        "by_project": by_project,
        "by_profile": by_profile,
        "days": days,
    }))
}

// ---------------------------------------------------------------------------
// Streaming chat
// ---------------------------------------------------------------------------

fn sse_frame(event: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

struct ChannelStream {
    rx: mpsc::Receiver<Bytes>,
}

impl Stream for ChannelStream {
    type Item = Result<Bytes, std::convert::Infallible>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(b)) => Poll::Ready(Some(Ok(b))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// `POST /api/ai/chat/stream`: same validation/auth as
/// `/api/ai/chat`, but the reply streams as SSE. Validation and
/// config errors are plain HTTP errors before the stream opens;
/// upstream failures after that arrive as `event: error`.
pub(crate) async fn ai_chat_stream(
    State(state): State<AppState>,
    Extension(caller): Extension<AiCaller>,
    Json(req): Json<AiChatRequest>,
) -> Response {
    let (temperature, max_tokens) = match validate_ai_chat(&req) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let profile = match resolve_profile(&state, &caller, req.profile.as_deref()) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let prompt_chars: String = req
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let (tx, rx) = mpsc::channel::<Bytes>(32);
    let _ = tx.try_send(sse_frame(
        "start",
        &json!({"model": profile.cfg.model, "profile": profile.name}),
    ));
    let state2 = state.clone();
    std::thread::spawn(move || {
        stream_upstream(
            state2,
            caller,
            profile,
            req,
            temperature,
            max_tokens,
            prompt_chars,
            tx,
        );
    });
    let mut resp = Response::new(Body::from_stream(ChannelStream { rx }));
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        "text/event-stream".parse().expect("static header"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        "no-cache".parse().expect("static header"),
    );
    headers.insert("x-accel-buffering", "no".parse().expect("static header"));
    resp
}

/// Blocking upstream streaming call. Sends delta frames as they
/// arrive; a failed send means the client disconnected, so we
/// stop reading and drop the response (cancelling upstream).
#[allow(clippy::too_many_arguments)]
fn stream_upstream(
    state: AppState,
    caller: AiCaller,
    profile: AiProfile,
    req: AiChatRequest,
    temperature: f64,
    max_tokens: u32,
    prompt_text: String,
    tx: mpsc::Sender<Bytes>,
) {
    let started = std::time::Instant::now();
    let model = profile.cfg.model.clone();
    let finish = |ok: bool, error: &str, usage: TokenUsage| {
        record_usage(
            &state,
            &UsageRecord {
                caller: &caller,
                profile: &profile.name,
                model: &model,
                stream: true,
                ok,
                error,
                usage,
                latency_ms: started.elapsed().as_millis() as i64,
            },
        );
    };
    let send = |event: &str, data: Value| tx.blocking_send(sse_frame(event, &data)).is_ok();

    // Two attempts: with stream_options.include_usage, and —
    // for providers that reject it with 400 before streaming —
    // once without.
    let mut include_usage = true;
    let resp = loop {
        let mut payload = json!({
            "model": profile.cfg.model,
            "messages": req.messages,
            "temperature": temperature,
            "max_tokens": max_tokens,
            "stream": true,
        });
        if include_usage {
            payload["stream_options"] = json!({"include_usage": true});
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(
                profile.cfg.timeout_secs,
            )))
            .http_status_as_error(false)
            .build()
            .into();
        let url = format!("{}/chat/completions", profile.cfg.base_url);
        let mut request = agent.post(&url).header("Content-Type", "application/json");
        if !profile.cfg.api_key.is_empty() {
            request = request.header("Authorization", format!("Bearer {}", profile.cfg.api_key));
        }
        match request.send_json(&payload) {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if (200..300).contains(&status) {
                    break resp;
                }
                let mut resp = resp;
                let body = resp
                    .body_mut()
                    .with_config()
                    .limit(8 * 1024 * 1024)
                    .read_to_string()
                    .unwrap_or_default();
                if include_usage && status == 400 {
                    include_usage = false;
                    continue;
                }
                let detail = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|v| {
                        v.get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(|m| m.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| body.chars().take(240).collect());
                let msg = format!("AI 接口返回异常（HTTP {status}）：{detail}");
                send("error", json!({"error": msg}));
                finish(false, &msg, TokenUsage::default());
                return;
            }
            Err(e) => {
                let raw = e.to_string();
                let msg =
                    if raw.to_ascii_lowercase().contains("timeout") || raw.contains("timed out") {
                        format!(
                            "AI 接口请求超时（{} 秒），请检查模型响应速度或网络",
                            profile.cfg.timeout_secs
                        )
                    } else {
                        format!("无法连接 AI 服务：{raw}")
                    };
                send("error", json!({"error": msg}));
                finish(false, &msg, TokenUsage::default());
                return;
            }
        }
    };

    let mut resp = resp;
    let reader = BufReader::new(resp.body_mut().as_reader());
    let mut full = String::new();
    let mut usage: Option<TokenUsage> = None;
    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                let msg = format!("AI 流式响应中断：{e}");
                send("error", json!({"error": msg, "content": full}));
                finish(
                    false,
                    &msg,
                    usage.unwrap_or(TokenUsage {
                        prompt: estimate_tokens(&prompt_text),
                        completion: estimate_tokens(&full),
                        from_upstream: false,
                    }),
                );
                return;
            }
        };
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            break;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if let Some(u) = usage_from_upstream(&v) {
            usage = Some(u);
        }
        if let Some(e) = v.get("error") {
            let msg = e
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("上游流式错误")
                .to_string();
            send("error", json!({"error": msg, "content": full}));
            finish(false, &msg, usage.unwrap_or_default());
            return;
        }
        let delta = v
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("delta"))
            .and_then(|d| d.get("content"))
            .and_then(|c| c.as_str())
            .unwrap_or("");
        if !delta.is_empty() {
            full.push_str(delta);
            if !send("delta", json!({"delta": delta})) {
                // Client disconnected: dropping `resp` here
                // closes the upstream connection.
                finish(
                    false,
                    "client_disconnected",
                    usage.unwrap_or(TokenUsage {
                        prompt: estimate_tokens(&prompt_text),
                        completion: estimate_tokens(&full),
                        from_upstream: false,
                    }),
                );
                return;
            }
        }
    }
    let usage = usage.unwrap_or(TokenUsage {
        prompt: estimate_tokens(&prompt_text),
        completion: estimate_tokens(&full),
        from_upstream: false,
    });
    if full.trim().is_empty() {
        let msg = "AI 接口未返回有效文本内容";
        send("error", json!({"error": msg}));
        finish(false, msg, usage);
        return;
    }
    send(
        "done",
        json!({
            "content": full,
            "model": model,
            "profile": profile.name,
            "usage": usage.to_json(),
            "latency_ms": started.elapsed().as_millis() as i64,
        }),
    );
    finish(true, "", usage);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_names_validated() {
        assert!(valid_profile_name("cheap-1"));
        assert!(!valid_profile_name(""));
        assert!(!valid_profile_name("a b"));
        assert!(!valid_profile_name("../x"));
    }

    #[test]
    fn estimate_and_usage_parse() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        let u =
            usage_from_upstream(&json!({"usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
                .unwrap();
        assert_eq!(u.total(), 15);
        assert!(u.from_upstream);
        assert!(usage_from_upstream(&json!({})).is_none());
    }

    #[test]
    fn caller_profile_permission() {
        let app = AiCaller::App {
            id: "bitable".into(),
            ai_profiles: vec!["cheap".into()],
        };
        assert!(app.may_use("default", "default"));
        assert!(app.may_use("cheap", "default"));
        assert!(!app.may_use("pricey", "default"));
        assert!(AiCaller::Master.may_use("pricey", "default"));
        let key = AiCaller::ApiKey {
            project: "bitable".into(),
        };
        assert!(key.may_use("default", "default"));
        assert!(!key.may_use("cheap", "default"));
    }
}
