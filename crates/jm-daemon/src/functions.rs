//! JS custom routes/functions (PocketBase-style backend extension).
//!
//! An app that declares the `functions` manifest permission may ship
//! `apps/<id>/functions/*.js`. Each file registers routes:
//!
//! ```js
//! base.route("GET", "/stats", (req) => {
//!   const docs = base.collection("bases").list();
//!   return { bases: docs.length };
//! });
//! ```
//!
//! Routes mount at `/api/projects/{project}/fn/<path>` — same shape
//! as the data API, so the existing project-binding auth applies:
//! an app token may only invoke its own project's functions, and
//! only when its manifest declares `functions` (master token: any).
//!
//! Sandbox: QuickJS (rquickjs), a fresh context per request (so
//! edits hot-reload with no daemon restart and no state leaks
//! between calls). No filesystem, process, `require`, or native
//! `fetch` exists in the context. The only host surface is the
//! injected `base` object, and every capability re-checks the
//! manifest: `base.kv` needs `data.kv`, `base.collection` needs
//! `data.collections`, `base.ai.chat` needs `ai.chat`, and
//! `base.fetch` only reaches hosts listed in the manifest's
//! `fetch_hosts`. Limits: JS execution deadline (default 5s,
//! `JM_FN_TIMEOUT_MS`), 64 MiB memory, 512 KiB stack; host calls
//! have their own timeouts (fetch 5s, AI per gateway config).
//! Handlers are synchronous; returning a Promise is an error.
//!
//! Scheduled jobs (task engine) reuse the same sandbox: a file may
//! also register `base.schedule("name", (payload) => {...})`
//! handlers, invoked by function jobs declared in the manifest
//! `schedules` list or created via the jobs API. `base.log` output
//! is captured into the job run record.

use crate::{
    AI_NOT_CONFIGURED, AppState, Caller, ai_upstream, authenticate, err, load_ai_config,
    request_token, unix_millis,
};
use axum::{
    Json,
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jm_contracts::{AiChatRequest, ApiError, AppManifest, permission_granted, valid_project_id};
use rquickjs::{Context, Ctx, Exception, Function, Object, Runtime, Value, function::Opt};
use std::{
    cell::RefCell,
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

const MAX_BODY_BYTES: usize = 1024 * 1024;
const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
const STACK_LIMIT: usize = 512 * 1024;

fn fn_timeout() -> Duration {
    let ms = std::env::var("JM_FN_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(5000)
        .clamp(100, 60_000);
    Duration::from_millis(ms)
}

/// Auth for `/api/projects/{project}/fn/...`: master token, or the
/// app token of the app whose id == project with `functions`
/// declared. Mirrors `data_auth`'s project binding.
pub(crate) async fn fn_auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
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
        ["api", "projects", project, "fn", ..] => *project,
        _ => return err(StatusCode::NOT_FOUND, "not found").into_response(),
    };
    let Some(token) = request_token(&req) else {
        return err(StatusCode::UNAUTHORIZED, "missing capability token").into_response();
    };
    match authenticate(&state, &token) {
        Caller::Master => next.run(req).await,
        Caller::App(m) if m.id != project => err(
            StatusCode::FORBIDDEN,
            "app token may only invoke its own project's functions",
        )
        .into_response(),
        Caller::App(m) if !permission_granted(&m.permissions, "functions") => err(
            StatusCode::FORBIDDEN,
            "permission functions not declared in app manifest",
        )
        .into_response(),
        Caller::App(_) => next.run(req).await,
        Caller::Invalid => err(StatusCode::UNAUTHORIZED, "invalid token").into_response(),
    }
}

struct FnRequest {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    content_type: String,
}

pub(crate) async fn fn_dispatch(
    State(state): State<AppState>,
    Path((project, path)): Path<(String, String)>,
    req: Request,
) -> Response {
    if !valid_project_id(&project) {
        return err(StatusCode::BAD_REQUEST, "invalid project id").into_response();
    }
    // Functions belong to an app: the manifest must exist and
    // declare `functions`, even for the master token / --no-auth.
    let Some(manifest) = state.effective_manifests().into_iter().find(|m| m.id == project) else {
        return err(StatusCode::NOT_FOUND, "app not found").into_response();
    };
    if !permission_granted(&manifest.permissions, "functions") {
        return err(
            StatusCode::FORBIDDEN,
            "permission functions not declared in app manifest",
        )
        .into_response();
    }
    let method = req.method().as_str().to_string();
    let query = req.uri().query().map(parse_query).unwrap_or_default();
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|v| (k.as_str().to_ascii_lowercase(), v.to_string()))
        })
        .collect();
    let content_type = headers
        .iter()
        .find(|(k, _)| k == "content-type")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let body = match axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES).await {
        Ok(b) => b.to_vec(),
        Err(_) => {
            return err(StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
        }
    };
    let request = FnRequest {
        method,
        path: format!("/{path}"),
        query,
        headers,
        body,
        content_type,
    };
    // QuickJS is blocking; run it off the async runtime. A fresh
    // runtime+context per request gives isolation and hot reload.
    let result =
        tokio::task::spawn_blocking(move || run_function(&state, &manifest, &request)).await;
    let (status, content_type, body) = match result {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "application/json".to_string(),
            serde_json::json!({ "error": format!("function runtime failure: {e}") }).to_string(),
        ),
    };
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .expect("response")
}

fn parse_query(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Load `apps/<id>/functions/*.js` (sorted by file name), using the
/// mtime cache so unchanged files are not re-read. Any edit is
/// picked up on the next request — no daemon restart.
fn load_sources(
    state: &AppState,
    app_id: &str,
) -> Result<Vec<(String, String)>, (StatusCode, String)> {
    let dir = state.apps_dir.join(app_id).join("functions");
    let mut files: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("js") && path.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut cache = state.fn_cache.lock().expect("fn cache mutex");
    let mut out = Vec::new();
    for path in files {
        let meta = std::fs::metadata(&path)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let len = meta.len();
        if let Some((cached_mtime, cached_len, source)) = cache.get(&path) {
            if *cached_mtime == mtime && *cached_len == len {
                out.push((
                    path.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    source.clone(),
                ));
                continue;
            }
        }
        let source = std::fs::read_to_string(&path).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("cannot read {}: {e}", path.display()),
            )
        })?;
        cache.insert(path.clone(), (mtime, len, source.clone()));
        out.push((
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            source,
        ));
    }
    Ok(out)
}

struct Route<'js> {
    method: String,
    pattern: String,
    handler: Function<'js>,
}

/// Match `/bases/:id/records` style patterns; returns params.
fn match_pattern(pattern: &str, path: &str) -> Option<HashMap<String, String>> {
    let p: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let a: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if p.len() != a.len() {
        return None;
    }
    let mut params = HashMap::new();
    for (want, got) in p.iter().zip(a.iter()) {
        if let Some(name) = want.strip_prefix(':') {
            params.insert(name.to_string(), percent_decode(got));
        } else if want != got {
            return None;
        }
    }
    Some(params)
}

struct FnEnv {
    state: AppState,
    manifest: AppManifest,
    /// base.log lines, captured for job run records.
    logs: std::sync::Mutex<Vec<String>>,
}

impl FnEnv {
    fn require(&self, permission: &str) -> Result<(), String> {
        if permission_granted(&self.manifest.permissions, permission) {
            Ok(())
        } else {
            Err(format!(
                "permission {permission} not declared in app manifest"
            ))
        }
    }

    fn db<T>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> Result<T, String>,
    ) -> Result<T, String> {
        self.state
            .with_db(&self.manifest.id, f)
            .map_err(|(_, Json(ApiError { error }))| error)
    }
}

fn json_error(status: StatusCode, message: &str) -> (StatusCode, String, String) {
    (
        status,
        "application/json".to_string(),
        serde_json::json!({ "error": message }).to_string(),
    )
}

/// Outcome of one scheduled-function invocation.
pub(crate) struct ScheduledOutcome {
    pub result: serde_json::Value,
    pub logs: Vec<String>,
}

/// Run a `base.schedule(name, handler)` handler in the same
/// sandbox as HTTP function routes. Caller (task engine) has
/// already re-checked `tasks` + `functions` permissions.
pub(crate) fn run_scheduled_function(
    state: &AppState,
    manifest: &AppManifest,
    name: &str,
    payload: &serde_json::Value,
) -> Result<ScheduledOutcome, (String, Vec<String>)> {
    let sources = load_sources(state, &manifest.id).map_err(|(_, msg)| (msg, Vec::new()))?;
    if sources.is_empty() {
        return Err((
            "app declares functions but has no functions/*.js files".into(),
            Vec::new(),
        ));
    }
    let env = Arc::new(FnEnv {
        state: state.clone(),
        manifest: manifest.clone(),
        logs: std::sync::Mutex::new(Vec::new()),
    });
    let outcome = with_sandbox(&env, |ctx, routes, schedules| {
        install_base(ctx, &env, routes, schedules)?;
        eval_sources(ctx, &sources)?;
        let schedules = schedules.borrow();
        let Some(handler) = schedules.iter().find(|(n, _)| n == name).map(|(_, h)| h) else {
            let known: Vec<&str> = schedules.iter().map(|(n, _)| n.as_str()).collect();
            return Err(format!(
                "no base.schedule handler named {name:?} (registered: {known:?})"
            ));
        };
        let arg = parse_json(ctx, &payload.to_string())?;
        let value = handler
            .call::<_, Value>((arg,))
            .map_err(|e| js_error(ctx, e))?;
        if value.is_promise() {
            return Err(
                "async scheduled handlers are not supported; capability APIs are synchronous"
                    .to_string(),
            );
        }
        match stringify(ctx, &value)? {
            Some(text) => Ok(serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)),
            None => Ok(serde_json::Value::Null),
        }
    });
    let logs = env.logs.lock().expect("log mutex").clone();
    match outcome {
        Ok(result) => Ok(ScheduledOutcome { result, logs }),
        Err(msg) => Err((msg, logs)),
    }
}

type Routes<'js> = Rc<RefCell<Vec<Route<'js>>>>;
type Schedules<'js> = Rc<RefCell<Vec<(String, Function<'js>)>>>;

/// Fresh QuickJS runtime+context with the standard limits; the
/// closure receives the route/schedule registries that
/// `install_base` fills. Registries are cleared afterwards to
/// break reference cycles before runtime free.
fn with_sandbox<T>(
    env: &Arc<FnEnv>,
    f: impl for<'js> FnOnce(&Ctx<'js>, &Routes<'js>, &Schedules<'js>) -> Result<T, String>,
) -> Result<T, String> {
    let runtime = Runtime::new().map_err(|e| e.to_string())?;
    runtime.set_memory_limit(MEMORY_LIMIT);
    runtime.set_max_stack_size(STACK_LIMIT);
    let deadline = Instant::now() + fn_timeout();
    let timed_out = Arc::new(AtomicBool::new(false));
    {
        let timed_out = timed_out.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            if Instant::now() >= deadline {
                timed_out.store(true, Ordering::SeqCst);
                true // abort JS execution
            } else {
                false
            }
        })));
    }
    let context = Context::full(&runtime).map_err(|e| e.to_string())?;
    let result = context.with(|ctx| -> Result<T, String> {
        let routes: Routes = Rc::new(RefCell::new(Vec::new()));
        let schedules: Schedules = Rc::new(RefCell::new(Vec::new()));
        let outcome = f(&ctx, &routes, &schedules);
        routes.borrow_mut().clear();
        schedules.borrow_mut().clear();
        let _ = ctx.globals().set("base", Value::new_undefined(ctx.clone()));
        outcome
    });
    drop(context);
    runtime.run_gc();
    if timed_out.load(Ordering::SeqCst) {
        return Err(format!(
            "function execution timed out ({} ms limit)",
            fn_timeout().as_millis()
        ));
    }
    let _ = env;
    result
}

fn eval_sources(ctx: &Ctx<'_>, sources: &[(String, String)]) -> Result<(), String> {
    for (name, source) in sources {
        ctx.eval::<Value, _>(source.as_str())
            .map_err(|e| format!("{name}: {}", js_error(ctx, e)))?;
    }
    Ok(())
}

fn run_function(
    state: &AppState,
    manifest: &AppManifest,
    request: &FnRequest,
) -> (StatusCode, String, String) {
    let sources = match load_sources(state, &manifest.id) {
        Ok(s) => s,
        Err((status, msg)) => return json_error(status, &msg),
    };
    if sources.is_empty() {
        return json_error(
            StatusCode::NOT_FOUND,
            "app declares functions but has no functions/*.js files",
        );
    }
    let env = Arc::new(FnEnv {
        state: state.clone(),
        manifest: manifest.clone(),
        logs: std::sync::Mutex::new(Vec::new()),
    });
    let result = with_sandbox(&env, |ctx, routes, schedules| {
        run_in_context(ctx, &env, routes, schedules, &sources, request)
    });
    match result {
        Ok(r) => r,
        Err(msg) if msg.contains("timed out") => json_error(StatusCode::GATEWAY_TIMEOUT, &msg),
        Err(msg) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &msg),
    }
}

fn run_in_context<'js>(
    ctx: &Ctx<'js>,
    env: &Arc<FnEnv>,
    routes: &Routes<'js>,
    schedules: &Schedules<'js>,
    sources: &[(String, String)],
    request: &FnRequest,
) -> Result<(StatusCode, String, String), String> {
    install_base(ctx, env, routes, schedules)?;
    eval_sources(ctx, sources)?;
    let routes = routes.borrow();
    let mut path_matched = false;
    for route in routes.iter() {
        let Some(params) = match_pattern(&route.pattern, &request.path) else {
            continue;
        };
        if route.method != request.method {
            path_matched = true;
            continue;
        }
        let req_json = request_json(request, &params);
        let req_value = parse_json(ctx, &req_json.to_string())?;
        let value = route
            .handler
            .call::<_, Value>((req_value,))
            .map_err(|e| js_error(ctx, e))?;
        return response_value(ctx, value);
    }
    if path_matched {
        Ok(json_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "method not allowed for this function route",
        ))
    } else {
        Ok(json_error(
            StatusCode::NOT_FOUND,
            "no function route matches this path",
        ))
    }
}

fn request_json(request: &FnRequest, params: &HashMap<String, String>) -> serde_json::Value {
    let query: serde_json::Map<String, serde_json::Value> = request
        .query
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .collect();
    // Authorization never reaches function code.
    let headers: serde_json::Map<String, serde_json::Value> = request
        .headers
        .iter()
        .filter(|(k, _)| k != "authorization" && k != "cookie")
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .collect();
    let body_text = String::from_utf8_lossy(&request.body).into_owned();
    let body = if request.body.is_empty() {
        serde_json::Value::Null
    } else if request.content_type.contains("json") {
        serde_json::from_str(&body_text).unwrap_or(serde_json::Value::String(body_text.clone()))
    } else {
        serde_json::Value::String(body_text.clone())
    };
    serde_json::json!({
        "method": request.method,
        "path": request.path,
        "query": query,
        "params": params,
        "headers": headers,
        "body": body,
        "rawBody": body_text,
    })
}

/// Handler return value -> HTTP response. `null`/`undefined` = 204,
/// string = text/plain, `{status, body}` = explicit envelope,
/// anything else = JSON 200.
fn response_value<'js>(
    ctx: &Ctx<'js>,
    value: Value<'js>,
) -> Result<(StatusCode, String, String), String> {
    if value.is_null() || value.is_undefined() {
        return Ok((StatusCode::NO_CONTENT, "text/plain".into(), String::new()));
    }
    if value.is_promise() {
        return Err(
            "async function handlers are not supported; capability APIs are synchronous"
                .to_string(),
        );
    }
    if let Some(s) = value.as_string() {
        let text = s.to_string().map_err(|e| js_error(ctx, e))?;
        return Ok((StatusCode::OK, "text/plain; charset=utf-8".into(), text));
    }
    let Some(text) = stringify(ctx, &value)? else {
        return Ok((StatusCode::NO_CONTENT, "text/plain".into(), String::new()));
    };
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    if let Some(obj) = parsed.as_object() {
        if let (Some(status), Some(body)) =
            (obj.get("status").and_then(|s| s.as_u64()), obj.get("body"))
        {
            if obj.len() == 2 && (100..600).contains(&status) {
                let status = StatusCode::from_u16(status as u16)
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                return Ok(match body {
                    serde_json::Value::String(s) => {
                        (status, "text/plain; charset=utf-8".into(), s.clone())
                    }
                    serde_json::Value::Null => (status, "text/plain".into(), String::new()),
                    other => (status, "application/json".into(), other.to_string()),
                });
            }
        }
    }
    Ok((StatusCode::OK, "application/json".into(), text))
}

fn parse_json<'js>(ctx: &Ctx<'js>, text: &str) -> Result<Value<'js>, String> {
    let json: Object = ctx.globals().get("JSON").map_err(|e| js_error(ctx, e))?;
    let parse: Function = json.get("parse").map_err(|e| js_error(ctx, e))?;
    parse
        .call::<_, Value>((text,))
        .map_err(|e| js_error(ctx, e))
}

fn stringify<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Option<String>, String> {
    let json: Object = ctx.globals().get("JSON").map_err(|e| js_error(ctx, e))?;
    let stringify: Function = json.get("stringify").map_err(|e| js_error(ctx, e))?;
    let out: Value = stringify
        .call::<_, Value>((value.clone(),))
        .map_err(|e| js_error(ctx, e))?;
    if out.is_undefined() || out.is_null() {
        return Ok(None);
    }
    match out.as_string() {
        Some(s) => s.to_string().map(Some).map_err(|e| js_error(ctx, e)),
        None => Ok(None),
    }
}

/// Best-effort message from a JS exception (Error.message + stack
/// first line), never panicking on hostile values.
fn js_error(ctx: &Ctx<'_>, err: rquickjs::Error) -> String {
    let caught = ctx.catch();
    if let Some(obj) = caught.as_object() {
        if let Ok(message) = obj.get::<_, String>("message") {
            if !message.is_empty() {
                return message;
            }
        }
    }
    if let Some(s) = caught.as_string() {
        if let Ok(text) = s.to_string() {
            return text;
        }
    }
    err.to_string()
}

fn throw<'js, T>(ctx: &Ctx<'js>, message: &str) -> rquickjs::Result<T> {
    Err(Exception::throw_message(ctx, message))
}

/// Install the `base` capability object. This is the entire host
/// surface; everything else in the context is stock QuickJS.
fn install_base<'js>(
    ctx: &Ctx<'js>,
    env: &Arc<FnEnv>,
    routes: &Routes<'js>,
    schedules: &Schedules<'js>,
) -> Result<(), String> {
    let base = Object::new(ctx.clone()).map_err(|e| js_error(ctx, e))?;
    let set = |obj: &Object<'js>, key: &str, value: Value<'js>| -> Result<(), String> {
        obj.set(key, value).map_err(|e| js_error(ctx, e))
    };
    let func = |f: Function<'js>| -> Value<'js> { f.into() };

    base.set("appId", env.manifest.id.as_str())
        .map_err(|e| js_error(ctx, e))?;
    base.set("project", env.manifest.id.as_str())
        .map_err(|e| js_error(ctx, e))?;

    // base.route(method, pattern, handler)
    {
        let routes = routes.clone();
        let f = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  method: String,
                  pattern: String,
                  handler: Function<'js>|
                  -> rquickjs::Result<()> {
                let method = method.to_ascii_uppercase();
                if !matches!(method.as_str(), "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
                    return throw(&ctx, &format!("unsupported route method {method}"));
                }
                if !pattern.starts_with('/') || pattern.len() > 200 {
                    return throw(&ctx, "route pattern must start with / (max 200 chars)");
                }
                let mut routes = routes.borrow_mut();
                if routes
                    .iter()
                    .any(|r| r.method == method && r.pattern == pattern)
                {
                    return throw(&ctx, &format!("duplicate route {method} {pattern}"));
                }
                routes.push(Route {
                    method,
                    pattern,
                    handler,
                });
                Ok(())
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&base, "route", func(f))?;
    }

    // base.log(...args) -> daemon stderr + captured run log
    {
        let app_id = env.manifest.id.clone();
        let log_env = env.clone();
        let f = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, args: rquickjs::function::Rest<Value<'js>>| {
                let parts: Vec<String> = args
                    .0
                    .iter()
                    .map(|v| match v.as_string() {
                        Some(s) => s.to_string().unwrap_or_default(),
                        None => stringify(&ctx, v)
                            .ok()
                            .flatten()
                            .unwrap_or_else(|| "undefined".into()),
                    })
                    .collect();
                let line = parts.join(" ");
                eprintln!("[fn {app_id}] {line}");
                if let Ok(mut logs) = log_env.logs.lock() {
                    if logs.len() < 200 {
                        logs.push(line.chars().take(2000).collect());
                    }
                }
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&base, "log", func(f))?;
    }

    // base.schedule(name, handler) — task-engine entry point.
    // Registration only; the daemon decides when it runs (manifest
    // `schedules` declaration or a jobs-API function job).
    {
        let schedules = schedules.clone();
        let f = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, name: String, handler: Function<'js>| -> rquickjs::Result<()> {
                if name.is_empty() || name.len() > 100 {
                    return throw(&ctx, "schedule handler name must be 1..=100 chars");
                }
                let mut schedules = schedules.borrow_mut();
                if schedules.iter().any(|(n, _)| n == &name) {
                    return throw(&ctx, &format!("duplicate schedule handler {name}"));
                }
                schedules.push((name, handler));
                Ok(())
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&base, "schedule", func(f))?;
    }

    // base.kv.get/set/delete/keys (permission: data.kv)
    {
        let kv = Object::new(ctx.clone()).map_err(|e| js_error(ctx, e))?;
        let e1 = env.clone();
        let get = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, key: String| -> rquickjs::Result<Value<'js>> {
                if let Err(m) = e1.require("data.kv") {
                    return throw(&ctx, &m);
                }
                match e1.db(|conn| {
                    conn.query_row("SELECT value FROM kv WHERE key = ?1", [&key], |row| {
                        row.get::<_, String>(0)
                    })
                    .optional()
                    .map_err(|e| e.to_string())
                }) {
                    Ok(Some(raw)) => {
                        parse_json(&ctx, &raw).map_err(|m| Exception::throw_message(&ctx, &m))
                    }
                    Ok(None) => Ok(Value::new_null(ctx.clone())),
                    Err(m) => throw(&ctx, &m),
                }
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&kv, "get", func(get))?;
        let e2 = env.clone();
        let set_fn = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, key: String, value: Value<'js>| -> rquickjs::Result<()> {
                if let Err(m) = e2.require("data.kv") {
                    return throw(&ctx, &m);
                }
                let raw = match stringify(&ctx, &value) {
                    Ok(Some(s)) => s,
                    Ok(None) => "null".to_string(),
                    Err(m) => return throw(&ctx, &m),
                };
                match e2.db(|conn| {
                    conn.execute(
                        "INSERT INTO kv (key, value) VALUES (?1, ?2)
                         ON CONFLICT(key) DO UPDATE SET value = ?2, updated_at = unixepoch()",
                        rusqlite::params![key, raw],
                    )
                    .map_err(|e| e.to_string())?;
                    Ok(())
                }) {
                    Ok(()) => Ok(()),
                    Err(m) => throw(&ctx, &m),
                }
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&kv, "set", func(set_fn))?;
        let e3 = env.clone();
        let delete = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, key: String| -> rquickjs::Result<bool> {
                if let Err(m) = e3.require("data.kv") {
                    return throw(&ctx, &m);
                }
                match e3.db(|conn| {
                    conn.execute("DELETE FROM kv WHERE key = ?1", [&key])
                        .map_err(|e| e.to_string())
                }) {
                    Ok(n) => Ok(n > 0),
                    Err(m) => throw(&ctx, &m),
                }
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&kv, "delete", func(delete))?;
        let e4 = env.clone();
        let keys = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
                if let Err(m) = e4.require("data.kv") {
                    return throw(&ctx, &m);
                }
                match e4.db(|conn| {
                    let mut stmt = conn
                        .prepare("SELECT key FROM kv ORDER BY key")
                        .map_err(|e| e.to_string())?;
                    let rows = stmt
                        .query_map([], |row| row.get::<_, String>(0))
                        .map_err(|e| e.to_string())?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|e| e.to_string())
                }) {
                    Ok(keys) => parse_json(
                        &ctx,
                        &serde_json::Value::Array(
                            keys.into_iter().map(serde_json::Value::String).collect(),
                        )
                        .to_string(),
                    )
                    .map_err(|m| Exception::throw_message(&ctx, &m)),
                    Err(m) => throw(&ctx, &m),
                }
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&kv, "keys", func(keys))?;
        set(&base, "kv", kv.into())?;
    }

    // base.collection(name).list/get/put/create/delete
    // (permission: data.collections)
    {
        let env = env.clone();
        let f = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, name: String| -> rquickjs::Result<Object<'js>> {
                if !valid_project_id(&name) {
                    return throw(&ctx, "invalid collection name");
                }
                let obj = Object::new(ctx.clone())?;
                let e = env.clone();
                let n = name.clone();
                obj.set(
                    "list",
                    Function::new(
                        ctx.clone(),
                        move |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
                            if let Err(m) = e.require("data.collections") {
                                return throw(&ctx, &m);
                            }
                            match e.db(|conn| {
                                let mut stmt = conn
                                    .prepare(
                                        "SELECT doc FROM documents WHERE collection = ?1 \
                                     ORDER BY updated_at, id",
                                    )
                                    .map_err(|e| e.to_string())?;
                                let rows = stmt
                                    .query_map([&n], |row| row.get::<_, String>(0))
                                    .map_err(|e| e.to_string())?;
                                rows.collect::<Result<Vec<_>, _>>()
                                    .map_err(|e| e.to_string())
                            }) {
                                Ok(docs) => {
                                    let joined = format!("[{}]", docs.join(","));
                                    parse_json(&ctx, &joined)
                                        .map_err(|m| Exception::throw_message(&ctx, &m))
                                }
                                Err(m) => throw(&ctx, &m),
                            }
                        },
                    )?,
                )?;
                let e = env.clone();
                let n = name.clone();
                obj.set(
                    "get",
                    Function::new(
                        ctx.clone(),
                        move |ctx: Ctx<'js>, id: String| -> rquickjs::Result<Value<'js>> {
                            if let Err(m) = e.require("data.collections") {
                                return throw(&ctx, &m);
                            }
                            match e.db(|conn| {
                                conn.query_row(
                                    "SELECT doc FROM documents WHERE collection = ?1 AND id = ?2",
                                    rusqlite::params![n, id],
                                    |row| row.get::<_, String>(0),
                                )
                                .optional()
                                .map_err(|e| e.to_string())
                            }) {
                                Ok(Some(raw)) => parse_json(&ctx, &raw)
                                    .map_err(|m| Exception::throw_message(&ctx, &m)),
                                Ok(None) => Ok(Value::new_null(ctx.clone())),
                                Err(m) => throw(&ctx, &m),
                            }
                        },
                    )?,
                )?;
                let e = env.clone();
                let n = name.clone();
                obj.set(
                    "put",
                    Function::new(
                        ctx.clone(),
                        move |ctx: Ctx<'js>,
                              id: String,
                              doc: Value<'js>|
                              -> rquickjs::Result<Value<'js>> {
                            if let Err(m) = e.require("data.collections") {
                                return throw(&ctx, &m);
                            }
                            let raw = match stringify(&ctx, &doc) {
                                Ok(Some(s)) => s,
                                _ => return throw(&ctx, "document must be JSON-serializable"),
                            };
                            match upsert(&e, &n, &id, &raw) {
                                Ok(()) => Ok(doc),
                                Err(m) => throw(&ctx, &m),
                            }
                        },
                    )?,
                )?;
                let e = env.clone();
                let n = name.clone();
                obj.set(
                    "create",
                    Function::new(
                        ctx.clone(),
                        move |ctx: Ctx<'js>, doc: Value<'js>| -> rquickjs::Result<Value<'js>> {
                            if let Err(m) = e.require("data.collections") {
                                return throw(&ctx, &m);
                            }
                            let raw = match stringify(&ctx, &doc) {
                                Ok(Some(s)) => s,
                                _ => return throw(&ctx, "document must be JSON-serializable"),
                            };
                            let parsed: serde_json::Value =
                                serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
                            let id = parsed
                                .get("id")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .unwrap_or_else(|| format!("doc-{}", unix_millis()));
                            match upsert(&e, &n, &id, &raw) {
                                Ok(()) => parse_json(
                                    &ctx,
                                    &serde_json::json!({ "id": id, "document": parsed })
                                        .to_string(),
                                )
                                .map_err(|m| Exception::throw_message(&ctx, &m)),
                                Err(m) => throw(&ctx, &m),
                            }
                        },
                    )?,
                )?;
                let e = env.clone();
                let n = name;
                obj.set(
                    "delete",
                    Function::new(
                        ctx.clone(),
                        move |ctx: Ctx<'js>, id: String| -> rquickjs::Result<bool> {
                            if let Err(m) = e.require("data.collections") {
                                return throw(&ctx, &m);
                            }
                            match e.db(|conn| {
                                conn.execute(
                                    "DELETE FROM documents WHERE collection = ?1 AND id = ?2",
                                    rusqlite::params![n, id],
                                )
                                .map_err(|e| e.to_string())
                            }) {
                                Ok(n) => Ok(n > 0),
                                Err(m) => throw(&ctx, &m),
                            }
                        },
                    )?,
                )?;
                Ok(obj)
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&base, "collection", func(f))?;
    }

    // base.ai.chat(messages, opts?) (permission: ai.chat)
    {
        let ai = Object::new(ctx.clone()).map_err(|e| js_error(ctx, e))?;
        let env = env.clone();
        let chat = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  messages: Value<'js>,
                  opts: Opt<Value<'js>>|
                  -> rquickjs::Result<String> {
                if let Err(m) = env.require("ai.chat") {
                    return throw(&ctx, &m);
                }
                let messages_json = match stringify(&ctx, &messages) {
                    Ok(Some(s)) => s,
                    _ => return throw(&ctx, "messages must be a JSON array"),
                };
                let mut req: AiChatRequest =
                    match serde_json::from_str(&format!("{{\"messages\":{messages_json}}}")) {
                        Ok(r) => r,
                        Err(e) => return throw(&ctx, &format!("invalid messages: {e}")),
                    };
                if req.messages.is_empty() || req.messages.len() > 64 {
                    return throw(&ctx, "messages 数量须在 1..=64");
                }
                if let Some(opts) = opts.0 {
                    if let Ok(Some(raw)) = stringify(&ctx, &opts) {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                            req.temperature = v.get("temperature").and_then(|t| t.as_f64());
                            req.max_tokens = v
                                .get("maxTokens")
                                .or_else(|| v.get("max_tokens"))
                                .and_then(|t| t.as_u64())
                                .map(|t| t as u32);
                        }
                    }
                }
                let Some(cfg) = load_ai_config(&env.state.data_dir) else {
                    return throw(&ctx, AI_NOT_CONFIGURED);
                };
                let payload = serde_json::json!({
                    "model": cfg.model,
                    "messages": req.messages,
                    "temperature": req.temperature.unwrap_or(0.3),
                    "max_tokens": req.max_tokens.unwrap_or(1024),
                    "stream": false,
                });
                match ai_upstream(&cfg, &payload) {
                    Ok(content) => Ok(content),
                    Err((_, msg)) => throw(&ctx, &msg),
                }
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&ai, "chat", func(chat))?;
        set(&base, "ai", ai.into())?;
    }

    // base.fetch(url, opts?) — only manifest fetch_hosts.
    {
        let env = env.clone();
        let f = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  url: String,
                  opts: Opt<Value<'js>>|
                  -> rquickjs::Result<Value<'js>> {
                match controlled_fetch(&env, &url, &ctx, opts.0.as_ref()) {
                    Ok(v) => parse_json(&ctx, &v.to_string())
                        .map_err(|m| Exception::throw_message(&ctx, &m)),
                    Err(m) => throw(&ctx, &m),
                }
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&base, "fetch", func(f))?;
    }

    ctx.globals()
        .set("base", base)
        .map_err(|e| js_error(ctx, e))?;
    Ok(())
}

fn upsert(env: &FnEnv, collection: &str, id: &str, raw: &str) -> Result<(), String> {
    env.db(|conn| {
        conn.execute(
            "INSERT INTO documents (collection, id, doc) VALUES (?1, ?2, ?3)
             ON CONFLICT(collection, id) DO UPDATE SET doc = ?3, updated_at = unixepoch()",
            rusqlite::params![collection, id, raw],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
}

/// Synchronous outbound fetch, gated by the manifest `fetch_hosts`
/// allowlist (exact host, or host:port). Redirects are not
/// followed, so a whitelisted host cannot bounce the call to an
/// undeclared one. 5s timeout, 1 MiB response cap.
fn controlled_fetch<'js>(
    env: &FnEnv,
    url: &str,
    ctx: &Ctx<'js>,
    opts: Option<&Value<'js>>,
) -> Result<serde_json::Value, String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "fetch url must be http(s)://...".to_string())?;
    if scheme != "http" && scheme != "https" {
        return Err(format!("fetch scheme {scheme} not allowed"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if authority.contains('@') {
        return Err("fetch url must not contain credentials".to_string());
    }
    let host = authority
        .rsplit_once(':')
        .filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit()))
        .map(|(h, _)| h)
        .unwrap_or(authority)
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    let authority_lc = authority.to_ascii_lowercase();
    let allowed = env.manifest.fetch_hosts.iter().any(|h| {
        let h = h.trim().to_ascii_lowercase();
        h == host || h == authority_lc
    });
    if !allowed {
        return Err(format!(
            "fetch host {host} not declared in manifest fetch_hosts"
        ));
    }
    let mut method = "GET".to_string();
    let mut body: Option<String> = None;
    let mut headers: Vec<(String, String)> = Vec::new();
    if let Some(opts) = opts {
        if let Ok(Some(raw)) = stringify(ctx, opts) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(m) = v.get("method").and_then(|m| m.as_str()) {
                    method = m.to_ascii_uppercase();
                }
                if let Some(b) = v.get("body") {
                    body = Some(match b {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    });
                }
                if let Some(h) = v.get("headers").and_then(|h| h.as_object()) {
                    for (k, val) in h {
                        if let Some(val) = val.as_str() {
                            headers.push((k.clone(), val.to_string()));
                        }
                    }
                }
            }
        }
    }
    if !matches!(method.as_str(), "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
        return Err(format!("fetch method {method} not allowed"));
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into();
    // ureq splits builders by body presence; branch accordingly.
    let result = if matches!(method.as_str(), "GET" | "DELETE") {
        let mut request = if method == "GET" {
            agent.get(url)
        } else {
            agent.delete(url)
        };
        for (k, v) in &headers {
            request = request.header(k, v);
        }
        request.call()
    } else {
        let mut request = match method.as_str() {
            "POST" => agent.post(url),
            "PUT" => agent.put(url),
            "PATCH" => agent.patch(url),
            _ => agent.post(url),
        };
        for (k, v) in &headers {
            request = request.header(k, v);
        }
        request.send(body.as_deref().unwrap_or(""))
    };
    let mut resp = result.map_err(|e| format!("fetch failed: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_string()
        .map_err(|e| format!("fetch response read failed: {e}"))?;
    let json = serde_json::from_str::<serde_json::Value>(&text).unwrap_or(serde_json::Value::Null);
    Ok(serde_json::json!({ "status": status, "text": text, "json": json }))
}

use rusqlite::OptionalExtension;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_matching() {
        let p = match_pattern("/bases/:id/records", "/bases/abc/records").unwrap();
        assert_eq!(p["id"], "abc");
        assert!(match_pattern("/stats", "/stats").is_some());
        assert!(match_pattern("/stats", "/other").is_none());
        assert!(match_pattern("/a/:id", "/a").is_none());
        assert!(match_pattern("/a/:id", "/a/x/y").is_none());
    }

    #[test]
    fn query_and_percent_decoding() {
        let q = parse_query("a=1&b=%E4%B8%AD%E6%96%87&c");
        assert_eq!(q[0], ("a".into(), "1".into()));
        assert_eq!(q[1].1, "中文");
        assert_eq!(q[2], ("c".into(), String::new()));
    }
}
