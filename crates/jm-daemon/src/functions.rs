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
//! `data.collections`, `base.ai.chat` needs `ai.chat`,
//! `base.mail.send` needs `mail.send`, and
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
//!
//! Shared modules: entry files using `import`/`export` are
//! evaluated as ES modules and may import relative paths inside
//! the app's own `functions/` directory (conventionally
//! `functions/lib/*.js`):
//!
//! ```js
//! // functions/stats.js
//! import { summarize } from "./lib/util.js"; // ".js" optional
//! import { helper } from "lib/helper.js";   // lib/ = functions/lib/
//! ```
//!
//! The custom QuickJS loader rejects absolute paths, bare package
//! names, and anything escaping `functions/` (including via
//! symlinks); static import cycles are reported by name instead
//! of silently yielding half-initialized bindings. Files without
//! import/export keep the legacy sloppy-script evaluation, so
//! existing function files are unaffected. Every request builds a
//! fresh runtime and sources go through the mtime cache, so edits
//! to entry or lib files hot-reload on the next call.
//!
//! `base.fetchStream(url, opts?, onChunk)` is the streaming twin
//! of `base.fetch`: same `fetch_hosts` allowlist, no redirects,
//! 5s timeout; `onChunk(text, index)` fires per chunk in order
//! and the call returns `{status, bytes, chunks, truncated}`.
//! `opts.maxBytes` (default 1 MiB, max 16 MiB) caps the body —
//! hitting it stops the read and sets `truncated: true` rather
//! than buffering unbounded data. Each HTTP/scheduled execution
//! also lands in the unified log (source `function`) with its
//! duration and outcome.

use crate::{AppState, Caller, ai_upstream, auth, authenticate, err, request_token, unix_millis};
use axum::{
    Json,
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jm_contracts::{AiChatRequest, ApiError, AppManifest, permission_granted, valid_project_id};
use rquickjs::{
    Context, Ctx, Exception, Function, Module, Object, Runtime, Value,
    function::Opt,
    loader::{Loader, Resolver},
};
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
    // Manifest-declared public function prefixes (webhook
    // receivers): no capability token, the handler authenticates
    // the caller itself (e.g. bitable inbound per-base token).
    // Only waives the token gate when no token was presented at
    // all; a presented token is still fully checked below.
    if request_token(&req).is_none() {
        let fn_path = segments[4..].join("/");
        let public = state
            .effective_manifests()
            .iter()
            .find(|m| m.id == project)
            .is_some_and(|m| {
                permission_granted(&m.permissions, "functions")
                    && m.public_functions
                        .iter()
                        .any(|p| !p.is_empty() && fn_path.starts_with(p.trim_start_matches('/')))
            });
        if public {
            return next.run(req).await;
        }
    }
    let Some(token) = request_token(&req) else {
        return err(StatusCode::UNAUTHORIZED, "missing capability token").into_response();
    };
    // API key with `functions` scope (bypasses require_auth).
    match crate::apikeys::authenticate_key(&state, &token) {
        crate::apikeys::KeyAuth::Ok(info) => {
            return match crate::apikeys::authorize_project_key(&state, &info, project, "functions")
            {
                Ok(()) => next.run(req).await,
                Err(e) => e.into_response(),
            };
        }
        crate::apikeys::KeyAuth::Invalid(msg) => {
            return err(StatusCode::UNAUTHORIZED, msg).into_response();
        }
        crate::apikeys::KeyAuth::NotAKey => {}
    }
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
        Caller::App(_) => {
            // require_auth projects: a logged-in end user must
            // accompany the app token (master bypasses above).
            if let Err(e) = auth::enforce_user(&state, project, req.headers()) {
                return e.into_response();
            }
            next.run(req).await
        }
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
    let Some(manifest) = state
        .effective_manifests()
        .into_iter()
        .find(|m| m.id == project)
    else {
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
    // Current end user (if any) for `base.user`; fn_auth has
    // already enforced require_auth before we get here.
    let user = auth::session_user(&state, &project, req.headers());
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
        tokio::task::spawn_blocking(move || run_function(&state, &manifest, &request, user)).await;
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
    let mut out = Vec::new();
    for path in files {
        let source =
            read_cached(state, &path).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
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

/// Read one function source file through the mtime+len cache.
/// Shared by entry files and imported lib modules, so editing
/// either hot-reloads on the next invocation.
fn read_cached(state: &AppState, path: &std::path::Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let len = meta.len();
    let mut cache = state.fn_cache.lock().expect("fn cache mutex");
    if let Some((cached_mtime, cached_len, source)) = cache.get(path) {
        if *cached_mtime == mtime && *cached_len == len {
            return Ok(source.clone());
        }
    }
    let source = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    cache.insert(path.to_path_buf(), (mtime, len, source.clone()));
    Ok(source)
}

/// Resolve an import specifier to a normalized path relative to
/// the app's `functions/` dir (forward slashes, `.js` suffix).
/// Only `./`, `../` (staying inside `functions/`) and the `lib/`
/// shorthand are allowed; absolute paths, bare package names,
/// URLs and traversal out of `functions/` are rejected.
fn normalize_module(base: &str, name: &str) -> Result<String, String> {
    if name.is_empty() || name.contains('\\') || name.contains('\0') || name.contains("://") {
        return Err(format!("invalid module specifier {name:?}"));
    }
    let mut segments: Vec<&str> = Vec::new();
    let rest = if let Some(lib) = name.strip_prefix("lib/") {
        segments.push("lib");
        lib
    } else if name.starts_with("./") || name.starts_with("../") {
        // Relative to the importing module's directory.
        if let Some((dir, _)) = base.rsplit_once('/') {
            segments.extend(dir.split('/').filter(|s| !s.is_empty()));
        }
        name
    } else {
        return Err(format!(
            "module {name:?} not allowed: use a relative import (./lib/util.js) \
             or the lib/ shorthand inside functions/"
        ));
    };
    for seg in rest.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if segments.pop().is_none() {
                    return Err(format!(
                        "module {name:?} escapes the app functions/ directory"
                    ));
                }
            }
            s => segments.push(s),
        }
    }
    let mut joined = segments.join("/");
    if joined.is_empty() {
        return Err(format!("invalid module specifier {name:?}"));
    }
    if !joined.ends_with(".js") {
        if joined.rsplit('/').next().is_some_and(|f| f.contains('.')) {
            return Err(format!("module {name:?}: only .js modules can be imported"));
        }
        joined.push_str(".js");
    }
    Ok(joined)
}

/// Static import specifiers in one source file: line-anchored
/// `import ... from "x"`, `import "x"`, `export ... from "x"`.
/// (Dynamic `import()` is resolved by the loader at run time and
/// still confined by `normalize_module`.)
fn scan_imports(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in source.lines() {
        let line = line.trim_start();
        let rest = if let Some(r) = line.strip_prefix("import") {
            r
        } else if let Some(r) = line.strip_prefix("export") {
            r
        } else {
            continue;
        };
        if !rest.starts_with(|c: char| c.is_whitespace() || c == '"' || c == '\'') {
            continue; // e.g. `important = ...`
        }
        // Find the quoted specifier: after `from`, or the bare
        // side-effect import's own string.
        let spec = match rest.rfind("from") {
            Some(i) => rest[i + 4..].trim_start(),
            None if line.starts_with("import") => rest.trim_start(),
            None => continue,
        };
        let mut chars = spec.chars();
        if let Some(quote @ ('"' | '\'')) = chars.next() {
            if let Some(end) = chars.as_str().find(quote) {
                out.push(chars.as_str()[..end].to_string());
            }
        }
    }
    out
}

/// Does this entry file use ES module syntax? Files that don't
/// keep legacy script evaluation (sloppy mode, shared globals).
fn is_module_source(source: &str) -> bool {
    source.lines().any(|line| {
        let line = line.trim_start();
        ["import", "export"].iter().any(|kw| {
            line.strip_prefix(kw).is_some_and(|rest| {
                rest.starts_with(|c: char| {
                    c.is_whitespace() || c == '"' || c == '\'' || c == '{' || c == '*'
                })
            })
        })
    })
}

/// Walk the static import graph from the entry files and reject
/// cycles with the full chain, instead of QuickJS's silently
/// half-initialized live bindings. Also surfaces unresolvable
/// specifiers before any code runs.
fn check_import_graph(
    state: &AppState,
    app_id: &str,
    entries: &[(String, String)],
) -> Result<(), String> {
    fn visit(
        state: &AppState,
        app_id: &str,
        node: &str,
        source: &str,
        stack: &mut Vec<String>,
        done: &mut std::collections::HashSet<String>,
    ) -> Result<(), String> {
        if done.contains(node) {
            return Ok(());
        }
        if let Some(i) = stack.iter().position(|n| n == node) {
            let mut cycle = stack[i..].to_vec();
            cycle.push(node.to_string());
            return Err(format!("circular module import: {}", cycle.join(" -> ")));
        }
        stack.push(node.to_string());
        for spec in scan_imports(source) {
            let target = normalize_module(node, &spec).map_err(|e| format!("{node}: {e}"))?;
            if !done.contains(&target) {
                let path = state.apps_dir.join(app_id).join("functions").join(&target);
                let dep_source = read_cached(state, &path).map_err(|_| {
                    format!("{node}: cannot resolve module {spec:?} (functions/{target} not found)")
                })?;
                visit(state, app_id, &target, &dep_source, stack, done)?;
            }
        }
        stack.pop();
        done.insert(node.to_string());
        Ok(())
    }
    let mut done = std::collections::HashSet::new();
    for (name, source) in entries {
        if is_module_source(source) {
            visit(state, app_id, name, source, &mut Vec::new(), &mut done)?;
        }
    }
    Ok(())
}

struct FnResolver;

impl Resolver for FnResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        normalize_module(base, name)
            .map_err(|msg| rquickjs::Error::new_resolving_message(base, name, msg))
    }
}

/// Loads modules from the app's `functions/` dir only. The
/// canonicalized target must stay inside the canonicalized
/// functions dir, so symlinks cannot smuggle outside files in.
struct FnLoader {
    state: AppState,
    app_id: String,
}

impl Loader for FnLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, rquickjs::module::Declared>> {
        let fail = |msg: String| rquickjs::Error::new_loading_message(name, msg);
        // Defense in depth: the resolver already normalized, but
        // never trust a name that reaches the loader directly.
        let normalized = normalize_module("", &format!("./{name}")).map_err(fail)?;
        if normalized != name {
            return Err(fail(format!("module {name:?} is not normalized")));
        }
        let dir = self.state.apps_dir.join(&self.app_id).join("functions");
        let path = dir.join(name);
        let canon_dir = dir
            .canonicalize()
            .map_err(|e| fail(format!("functions dir unavailable: {e}")))?;
        let canon_path = path
            .canonicalize()
            .map_err(|_| fail(format!("module functions/{name} not found")))?;
        if !canon_path.starts_with(&canon_dir) {
            return Err(fail(format!(
                "module {name:?} escapes the app functions/ directory"
            )));
        }
        let source = read_cached(&self.state, &path).map_err(fail)?;
        Module::declare(ctx.clone(), name, source)
    }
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
    /// Logged-in end user for HTTP invocations (`base.user`);
    /// None for scheduled jobs and anonymous calls.
    user: Option<auth::UserInfo>,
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
            .map_err(|(_, Json(ApiError { error, .. }))| error)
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
        user: None,
        logs: std::sync::Mutex::new(Vec::new()),
    });
    let started = Instant::now();
    let outcome = with_sandbox(&env, |ctx, routes, schedules| {
        install_base(ctx, &env, routes, schedules)?;
        eval_sources(ctx, &env, &sources)?;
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
    emit_execution_log(
        &env,
        "schedule",
        name,
        outcome.is_ok(),
        started.elapsed(),
        outcome.as_ref().err().map(String::as_str),
    );
    match outcome {
        Ok(result) => Ok(ScheduledOutcome { result, logs }),
        Err(msg) => Err((msg, logs)),
    }
}

/// One unified-log row per function execution (HTTP route or
/// scheduled handler) with duration and outcome, so Console's
/// log page can answer "which functions ran, how long, did they
/// fail" without grepping stderr. `base.log` lines are separate.
fn emit_execution_log(
    env: &FnEnv,
    kind: &str,
    detail: &str,
    ok: bool,
    elapsed: Duration,
    error: Option<&str>,
) {
    crate::logs::emit(
        &env.state,
        if ok { "info" } else { "error" },
        "function",
        Some(&env.manifest.id),
        format!(
            "{kind} {detail} {} in {}ms{}",
            if ok { "ok" } else { "failed" },
            elapsed.as_millis(),
            error.map(|e| format!(": {e}")).unwrap_or_default()
        ),
        serde_json::json!({
            "app": env.manifest.id,
            "kind": kind,
            "detail": detail,
            "ok": ok,
            "duration_ms": elapsed.as_millis() as u64,
        }),
    );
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
    // Shared-module loader, confined to this app's functions/.
    runtime.set_loader(
        FnResolver,
        FnLoader {
            state: env.state.clone(),
            app_id: env.manifest.id.clone(),
        },
    );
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
    result
}

fn eval_sources(
    ctx: &Ctx<'_>,
    env: &Arc<FnEnv>,
    sources: &[(String, String)],
) -> Result<(), String> {
    check_import_graph(&env.state, &env.manifest.id, sources)?;
    for (name, source) in sources {
        if is_module_source(source) {
            // ES module: imports resolve through FnLoader. The
            // returned promise settles once top-level code (incl.
            // any top-level await) has run and routes registered.
            Module::evaluate(ctx.clone(), name.as_str(), source.as_str())
                .and_then(|promise| promise.finish::<()>())
                .map_err(|e| format!("{name}: {}", js_error(ctx, e)))?;
        } else {
            ctx.eval::<Value, _>(source.as_str())
                .map_err(|e| format!("{name}: {}", js_error(ctx, e)))?;
        }
    }
    Ok(())
}

fn run_function(
    state: &AppState,
    manifest: &AppManifest,
    request: &FnRequest,
    user: Option<auth::UserInfo>,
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
        user,
        logs: std::sync::Mutex::new(Vec::new()),
    });
    let started = Instant::now();
    let result = with_sandbox(&env, |ctx, routes, schedules| {
        run_in_context(ctx, &env, routes, schedules, &sources, request)
    });
    let detail = format!("{} {}", request.method, request.path);
    match result {
        Ok(r) => {
            emit_execution_log(
                &env,
                "http",
                &format!("{detail} -> {}", r.0.as_u16()),
                r.0.as_u16() < 500,
                started.elapsed(),
                None,
            );
            r
        }
        Err(msg) => {
            emit_execution_log(&env, "http", &detail, false, started.elapsed(), Some(&msg));
            if msg.contains("timed out") {
                json_error(StatusCode::GATEWAY_TIMEOUT, &msg)
            } else {
                json_error(StatusCode::INTERNAL_SERVER_ERROR, &msg)
            }
        }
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
    eval_sources(ctx, env, sources)?;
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
    // base.user: the logged-in end user {id, email, role} or
    // null (anonymous call, or scheduled job). Functions that
    // need per-user authorization check this themselves; the
    // require_auth gate only guarantees someone is logged in.
    match &env.user {
        Some(u) => {
            let user_obj = Object::new(ctx.clone()).map_err(|e| js_error(ctx, e))?;
            user_obj
                .set("id", u.id.as_str())
                .map_err(|e| js_error(ctx, e))?;
            user_obj
                .set("email", u.email.as_str())
                .map_err(|e| js_error(ctx, e))?;
            user_obj
                .set("role", u.role.as_str())
                .map_err(|e| js_error(ctx, e))?;
            set(&base, "user", user_obj.into())?;
        }
        None => set(&base, "user", Value::new_null(ctx.clone()))?,
    }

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
                crate::logs::emit(
                    &log_env.state,
                    "info",
                    "function",
                    Some(&app_id),
                    line.clone(),
                    serde_json::json!({ "app": app_id }),
                );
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
                let parsed: serde_json::Value =
                    serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
                match crate::kv_set(&e2.state, &e2.manifest.id, &key, &parsed, None)
                    .map_err(|e| e.1.0.error)
                {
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
                match crate::kv_remove(&e3.state, &e3.manifest.id, &key, None)
                    .map_err(|e| e.1.0.error)
                {
                    Ok(n) => Ok(n),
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

    // base.collection(name).list/get/put/create/delete/query/search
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
                let n = name.clone();
                obj.set(
                    "query",
                    Function::new(
                        ctx.clone(),
                        move |ctx: Ctx<'js>,
                              opts: Opt<Value<'js>>|
                              -> rquickjs::Result<Value<'js>> {
                            if let Err(m) = e.require("data.collections") {
                                return throw(&ctx, &m);
                            }
                            let raw = match opts.0 {
                                Some(v) => match stringify(&ctx, &v) {
                                    Ok(Some(s)) => s,
                                    _ => return throw(&ctx, "query options must be JSON"),
                                },
                                None => "{}".to_string(),
                            };
                            let req: crate::query::QueryRequest = match serde_json::from_str(&raw) {
                                Ok(r) => r,
                                Err(err) => return throw(&ctx, &format!("invalid query: {err}")),
                            };
                            match e.db(|conn| crate::query::run_query(conn, &n, &req)) {
                                Ok(out) => parse_json(
                                    &ctx,
                                    &serde_json::json!({
                                        "documents": out.documents,
                                        "count": out.count,
                                    })
                                    .to_string(),
                                )
                                .map_err(|m| Exception::throw_message(&ctx, &m)),
                                Err(m) => throw(&ctx, &m),
                            }
                        },
                    )?,
                )?;
                let e = env.clone();
                let n = name.clone();
                obj.set(
                    "search",
                    Function::new(
                        ctx.clone(),
                        move |ctx: Ctx<'js>,
                              q: String,
                              opts: Opt<Value<'js>>|
                              -> rquickjs::Result<Value<'js>> {
                            if let Err(m) = e.require("data.collections") {
                                return throw(&ctx, &m);
                            }
                            let mut req = crate::query::SearchRequest {
                                q,
                                limit: None,
                                offset: None,
                            };
                            if let Some(v) = opts.0 {
                                if let Ok(Some(raw)) = stringify(&ctx, &v) {
                                    let parsed: serde_json::Value =
                                        serde_json::from_str(&raw).unwrap_or_default();
                                    req.limit = parsed.get("limit").and_then(|x| x.as_i64());
                                    req.offset = parsed.get("offset").and_then(|x| x.as_i64());
                                }
                            }
                            match e.db(|conn| crate::query::run_search(conn, &n, &req)) {
                                Ok(out) => parse_json(
                                    &ctx,
                                    &serde_json::json!({
                                        "documents": out.documents,
                                        "count": out.count,
                                    })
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
                            match crate::remove_doc(&e.state, &e.manifest.id, &n, &id, None)
                                .map_err(|e| e.1.0.error)
                            {
                                Ok(n) => Ok(n),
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
                            req.profile = v
                                .get("profile")
                                .and_then(|t| t.as_str())
                                .map(str::to_string);
                        }
                    }
                }
                let caller = crate::ai::AiCaller::App {
                    id: env.manifest.id.clone(),
                    ai_profiles: env.manifest.ai_profiles.clone(),
                };
                let profile =
                    match crate::ai::resolve_profile(&env.state, &caller, req.profile.as_deref()) {
                        Ok(p) => p,
                        Err((_, e)) => return throw(&ctx, &e.0.error),
                    };
                let prompt_text = req
                    .messages
                    .iter()
                    .map(|m| m.content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let payload = serde_json::json!({
                    "model": profile.cfg.model,
                    "messages": req.messages,
                    "temperature": req.temperature.unwrap_or(0.3),
                    "max_tokens": req.max_tokens.unwrap_or(1024),
                    "stream": false,
                });
                let started = std::time::Instant::now();
                let result = ai_upstream(&profile.cfg, &payload);
                let latency_ms = started.elapsed().as_millis() as i64;
                match result {
                    Ok(up) => {
                        crate::ai::record_usage(
                            &env.state,
                            &crate::ai::UsageRecord {
                                caller: &caller,
                                profile: &profile.name,
                                model: &profile.cfg.model,
                                stream: false,
                                ok: true,
                                error: "",
                                usage: up.usage.unwrap_or(crate::ai::TokenUsage {
                                    prompt: crate::ai::estimate_tokens(&prompt_text),
                                    completion: crate::ai::estimate_tokens(&up.content),
                                    from_upstream: false,
                                }),
                                latency_ms,
                            },
                        );
                        Ok(up.content)
                    }
                    Err((_, msg)) => {
                        crate::ai::record_usage(
                            &env.state,
                            &crate::ai::UsageRecord {
                                caller: &caller,
                                profile: &profile.name,
                                model: &profile.cfg.model,
                                stream: false,
                                ok: false,
                                error: &msg,
                                usage: crate::ai::TokenUsage::default(),
                                latency_ms,
                            },
                        );
                        throw(&ctx, &msg)
                    }
                }
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&ai, "chat", func(chat))?;
        set(&base, "ai", ai.into())?;
    }

    // base.mail.send({to, subject, text?, html?, vars?})
    // (permission: mail.send). Synchronous like base.ai.chat;
    // unconfigured SMTP throws the explicit setup hint.
    {
        let mail = Object::new(ctx.clone()).map_err(|e| js_error(ctx, e))?;
        let env = env.clone();
        let send = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, opts: Value<'js>| -> rquickjs::Result<Value<'js>> {
                if let Err(m) = env.require("mail.send") {
                    return throw(&ctx, &m);
                }
                let raw = match stringify(&ctx, &opts) {
                    Ok(Some(s)) => s,
                    _ => return throw(&ctx, "base.mail.send 参数须为对象"),
                };
                let req: serde_json::Value = match serde_json::from_str(&raw) {
                    Ok(v) => v,
                    Err(e) => return throw(&ctx, &format!("invalid mail options: {e}")),
                };
                let mail_req = match crate::messaging::parse_mail_request(&req) {
                    Ok(m) => m,
                    Err(e) => return throw(&ctx, &e),
                };
                match crate::messaging::send_mail_logged(&env.state, &env.manifest.id, &mail_req) {
                    Ok(id) => parse_json(
                        &ctx,
                        &serde_json::json!({ "ok": true, "id": id }).to_string(),
                    )
                    .map_err(|m| Exception::throw_message(&ctx, &m)),
                    Err((_, msg, _)) => throw(&ctx, &msg),
                }
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&mail, "send", func(send))?;
        set(&base, "mail", mail.into())?;
    }

    // base.webhook.trigger(url, payload, event?) (permission:
    // webhooks). Same signed/retried/SSRF-checked pipeline as the
    // HTTP trigger; private targets refused. Synchronous, waits
    // for the first attempt so automation rules log truthfully.
    {
        let webhook = Object::new(ctx.clone()).map_err(|e| js_error(ctx, e))?;
        let env = env.clone();
        let trigger = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  url: String,
                  payload: Opt<Value<'js>>,
                  event: Opt<String>|
                  -> rquickjs::Result<Value<'js>> {
                if let Err(m) = env.require("webhooks") {
                    return throw(&ctx, &m);
                }
                let payload_json = match &payload.0 {
                    Some(v) => match stringify(&ctx, v) {
                        Ok(Some(s)) => serde_json::from_str(&s).unwrap_or(serde_json::Value::Null),
                        _ => serde_json::Value::Null,
                    },
                    None => serde_json::json!({}),
                };
                match crate::messaging::trigger_blocking(
                    &env.state,
                    &env.manifest.id,
                    &url,
                    payload_json,
                    event.0.as_deref().unwrap_or(""),
                ) {
                    Ok(v) => parse_json(&ctx, &v.to_string())
                        .map_err(|m| Exception::throw_message(&ctx, &m)),
                    Err(m) => throw(&ctx, &m),
                }
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&webhook, "trigger", func(trigger))?;
        set(&base, "webhook", webhook.into())?;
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

    // base.fetchStream(url, opts?, onChunk) — streaming twin of
    // base.fetch: onChunk(text, index) per chunk, in order;
    // returns {status, bytes, chunks, truncated}. Same allowlist
    // / no-redirect / timeout; opts.maxBytes caps the body.
    {
        let env = env.clone();
        let f = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  url: String,
                  opts: Opt<Value<'js>>,
                  on_chunk: Opt<Function<'js>>|
                  -> rquickjs::Result<Value<'js>> {
                // Allow fetchStream(url, onChunk) with opts omitted.
                let (opts, on_chunk) = match (opts.0, on_chunk.0) {
                    (Some(v), None) if v.is_function() => {
                        use rquickjs::FromJs as _;
                        (None, Function::from_js(&ctx, v).ok())
                    }
                    (o, c) => (o, c),
                };
                let Some(on_chunk) = on_chunk else {
                    return throw(
                        &ctx,
                        "base.fetchStream(url, opts?, onChunk) needs an onChunk callback",
                    );
                };
                match controlled_fetch_stream(&env, &url, &ctx, opts.as_ref(), &on_chunk) {
                    Ok(v) => parse_json(&ctx, &v.to_string())
                        .map_err(|m| Exception::throw_message(&ctx, &m)),
                    Err(m) => throw(&ctx, &m),
                }
            },
        )
        .map_err(|e| js_error(ctx, e))?;
        set(&base, "fetchStream", func(f))?;
    }

    ctx.globals()
        .set("base", base)
        .map_err(|e| js_error(ctx, e))?;
    Ok(())
}

fn upsert(env: &FnEnv, collection: &str, id: &str, raw: &str) -> Result<(), String> {
    let document: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
    crate::upsert_doc(&env.state, &env.manifest.id, collection, id, &document)
        .map_err(|e| e.1.0.error)
}

/// Validate + issue an outbound fetch gated by the manifest
/// `fetch_hosts` allowlist (exact host, or host:port). Redirects
/// are not followed, so a whitelisted host cannot bounce the
/// call to an undeclared one. 5s global timeout. Returns the
/// status, the live response (body unread), and parsed opts.
fn fetch_open<'js>(
    env: &FnEnv,
    url: &str,
    ctx: &Ctx<'js>,
    opts: Option<&Value<'js>>,
) -> Result<(u16, ureq::http::Response<ureq::Body>, serde_json::Value), String> {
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
    let mut opts_json = serde_json::Value::Null;
    if let Some(opts) = opts {
        if let Ok(Some(raw)) = stringify(ctx, opts) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                opts_json = v.clone();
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
    let resp = result.map_err(|e| format!("fetch failed: {e}"))?;
    let status = resp.status().as_u16();
    Ok((status, resp, opts_json))
}

/// `base.fetch`: whole body, 1 MiB cap.
fn controlled_fetch<'js>(
    env: &FnEnv,
    url: &str,
    ctx: &Ctx<'js>,
    opts: Option<&Value<'js>>,
) -> Result<serde_json::Value, String> {
    let (status, mut resp, _) = fetch_open(env, url, ctx, opts)?;
    let text = resp
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_string()
        .map_err(|e| format!("fetch response read failed: {e}"))?;
    let json = serde_json::from_str::<serde_json::Value>(&text).unwrap_or(serde_json::Value::Null);
    Ok(serde_json::json!({ "status": status, "text": text, "json": json }))
}

const FETCH_STREAM_DEFAULT_MAX: u64 = 1024 * 1024;
const FETCH_STREAM_HARD_MAX: u64 = 16 * 1024 * 1024;

/// Decode as much UTF-8 as possible, holding an incomplete
/// trailing sequence in `carry` for the next chunk so multi-byte
/// characters split across chunks survive.
fn decode_chunk(carry: &mut Vec<u8>, chunk: &[u8], last: bool) -> String {
    carry.extend_from_slice(chunk);
    match std::str::from_utf8(carry) {
        Ok(s) => {
            let out = s.to_string();
            carry.clear();
            out
        }
        Err(e) => {
            let valid = e.valid_up_to();
            let out = String::from_utf8_lossy(&carry[..valid]).into_owned();
            if last || e.error_len().is_some() {
                // Genuinely invalid bytes (or final flush): lossy.
                let rest = String::from_utf8_lossy(&carry[valid..]).into_owned();
                carry.clear();
                out + &rest
            } else {
                carry.drain(..valid);
                out
            }
        }
    }
}

/// `base.fetchStream`: read the body in chunks, invoking
/// `onChunk(text, index)` in order. `opts.maxBytes` (default
/// 1 MiB, hard max 16 MiB) caps delivered bytes; exceeding it
/// stops the read with `truncated: true`. `opts.chunkBytes`
/// (1..=64 KiB, default 16 KiB) sizes each read/callback.
fn controlled_fetch_stream<'js>(
    env: &FnEnv,
    url: &str,
    ctx: &Ctx<'js>,
    opts: Option<&Value<'js>>,
    on_chunk: &Function<'js>,
) -> Result<serde_json::Value, String> {
    use std::io::Read as _;
    let (status, mut resp, opts_json) = fetch_open(env, url, ctx, opts)?;
    let max_bytes = opts_json
        .get("maxBytes")
        .and_then(|v| v.as_u64())
        .unwrap_or(FETCH_STREAM_DEFAULT_MAX)
        .clamp(1, FETCH_STREAM_HARD_MAX);
    let chunk_bytes = opts_json
        .get("chunkBytes")
        .and_then(|v| v.as_u64())
        .unwrap_or(16 * 1024)
        .clamp(1, 64 * 1024) as usize;
    let mut reader = resp.body_mut().as_reader();
    let mut buf = vec![0u8; chunk_bytes];
    let mut carry: Vec<u8> = Vec::new();
    let mut delivered: u64 = 0;
    let mut chunks: u64 = 0;
    let mut truncated = false;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("fetch response read failed: {e}"))?;
        if n == 0 {
            break;
        }
        let remaining = max_bytes.saturating_sub(delivered);
        let take = (n as u64).min(remaining) as usize;
        if take > 0 {
            let text = decode_chunk(&mut carry, &buf[..take], false);
            on_chunk
                .call::<_, Value>((text, chunks))
                .map_err(|e| format!("fetchStream onChunk failed: {}", js_error(ctx, e)))?;
            delivered += take as u64;
            chunks += 1;
        }
        if take < n {
            truncated = true;
            break;
        }
        if delivered >= max_bytes {
            // Probe one more byte to report truncation truthfully
            // when the body ends exactly at the cap.
            let mut probe = [0u8; 1];
            truncated = reader.read(&mut probe).map(|m| m > 0).unwrap_or(false);
            break;
        }
    }
    if !carry.is_empty() && !truncated {
        let text = decode_chunk(&mut carry, &[], true);
        if !text.is_empty() {
            on_chunk
                .call::<_, Value>((text, chunks))
                .map_err(|e| format!("fetchStream onChunk failed: {}", js_error(ctx, e)))?;
            chunks += 1;
        }
    }
    Ok(serde_json::json!({
        "status": status,
        "bytes": delivered,
        "chunks": chunks,
        "truncated": truncated,
    }))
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
    fn module_normalization() {
        assert_eq!(
            normalize_module("main.js", "./lib/util.js").unwrap(),
            "lib/util.js"
        );
        assert_eq!(
            normalize_module("main.js", "./lib/util").unwrap(),
            "lib/util.js"
        );
        assert_eq!(normalize_module("lib/a.js", "./b.js").unwrap(), "lib/b.js");
        assert_eq!(
            normalize_module("lib/deep/a.js", "../b.js").unwrap(),
            "lib/b.js"
        );
        assert_eq!(
            normalize_module("main.js", "lib/helper.js").unwrap(),
            "lib/helper.js"
        );
        // Traversal / absolute / bare / non-js all rejected.
        assert!(normalize_module("main.js", "../secret.js").is_err());
        assert!(normalize_module("lib/a.js", "../../secret.js").is_err());
        assert!(normalize_module("main.js", "/etc/passwd.js").is_err());
        assert!(normalize_module("main.js", "lodash").is_err());
        assert!(normalize_module("main.js", "https://x.test/a.js").is_err());
        assert!(normalize_module("main.js", "./data.json").is_err());
        assert!(normalize_module("main.js", "./lib\\util.js").is_err());
    }

    #[test]
    fn import_scanning() {
        let src = "import { a } from \"./lib/a.js\";\n\
                   import './side.js';\n\
                   export { b } from \"lib/b\";\n\
                   const important = 1;\n\
                   import def from './c.js';";
        assert_eq!(
            scan_imports(src),
            vec!["./lib/a.js", "./side.js", "lib/b", "./c.js"]
        );
        assert!(is_module_source(src));
        assert!(!is_module_source("base.route('GET','/x',()=>1)"));
    }

    #[test]
    fn chunk_decoding_split_multibyte() {
        let bytes = "中文abc".as_bytes();
        let mut carry = Vec::new();
        let a = decode_chunk(&mut carry, &bytes[..2], false);
        let b = decode_chunk(&mut carry, &bytes[2..], false);
        assert_eq!(format!("{a}{b}"), "中文abc");
        assert!(carry.is_empty());
    }

    #[test]
    fn query_and_percent_decoding() {
        let q = parse_query("a=1&b=%E4%B8%AD%E6%96%87&c");
        assert_eq!(q[0], ("a".into(), "1".into()));
        assert_eq!(q[1].1, "中文");
        assert_eq!(q[2], ("c".into(), String::new()));
    }
}
