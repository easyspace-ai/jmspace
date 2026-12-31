//! jm-daemon: the jmspace BaaS backend.
//!
//! Runs standalone (`cargo run -p jm-daemon`) with no browser/shell
//! involved, so the same binary serves the local desktop base and a
//! server deployment. Apps talk to it over HTTP via the JS SDK;
//! the shell only spawns/connects to it, never links its internals.
//!
//! Config (flags override env):
//!   --addr <host:port>   JM_DAEMON_ADDR   default 127.0.0.1:8787
//!   --data-dir <path>    JM_DATA_DIR      default per-user data dir
//!                                         (see jm_contracts::default_data_dir)
//!   --apps-dir <path>    JM_APPS_DIR      default ./apps
//!   --allowed-hosts <a,b> JM_ALLOWED_HOSTS extra Host values to accept
//!   --no-auth                             DISABLE auth (dev escape hatch)
//!
//! AI gateway: model config lives in `<data-dir>/ai.json`
//! (`{"base_url","model","api_key","timeout_secs"}`, keep it 0600)
//! or env JM_AI_BASE_URL / JM_AI_MODEL / JM_AI_API_KEY /
//! JM_AI_TIMEOUT_SECS (env wins; AI_* names also accepted). Any
//! OpenAI-compatible endpoint works, including local Ollama
//! (http://127.0.0.1:11434/v1). The key never leaves the daemon:
//! apps call POST /api/ai/chat with their capability token and
//! must declare the `ai.chat` manifest permission.
//!
//! Capabilities: per-project KV, document collections, file storage,
//! static app hosting (`/apps/<app_id>/` serves
//! `<apps-dir>/<app_id>/dist/` with SPA fallback; zero-build apps
//! declaring `"static": true` in their manifest are served from
//! the app directory itself), the app
//! registry (`GET /api/apps`, scanned from `<apps-dir>/*/manifest.json`;
//! each app is served from its own origin `<app_id>.localhost:<port>`
//! so apps cannot read each other's injected token/storage, and
//! user/AI apps only get the permissions the user approved —
//! see install.rs),
//! AI-generated apps (master-only generate/preview/install
//! into `<data-dir>/apps/`, see appgen.rs), JS custom routes/functions (`apps/<id>/functions/*.js` in a
//! QuickJS sandbox, mounted at `/api/projects/<project>/fn/<path>`;
//! see functions.rs), and the task engine (cron/interval scheduled
//! function + crawl jobs with run history; see tasks.rs).
//!
//! Auth (on by default): a master token is generated on first start
//! and stored at `<data-dir>/master-token` (0600). Each app gets a
//! capability token derived from the master token + app id + its
//! manifest permission set, injected into the app's index page as
//! `window.__JM_APP__` when the daemon serves it. Data API calls
//! must present a token (`Authorization: Bearer <token>`, or
//! `?token=` for file URLs used by <img>); the daemon re-checks
//! that an app token only touches its own project and only uses
//! permissions its manifest declares. The master token has full
//! access (standalone/server deployments, SDK, admin tooling).
//! Host headers are validated (loopback or --allowed-hosts) against
//! DNS rebinding, and the data API sends no CORS headers.
//!
//! Data isolation: one SQLite file per project under
//! `<data-dir>/projects/<project>.db`.

mod appgen;
mod functions;
mod install;
mod mcp;
mod tasks;

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use jm_contracts::{
    AiChatRequest, AiChatResponse, AiConfigRequest, AiConfigResponse, AiStatusResponse, ApiError,
    AppInfo, AppManifest,
    AppRegistryResponse, CollectionListResponse, DocumentResponse, FileResponse, FileUploadRequest,
    HealthResponse, KvEntry, KvListResponse, KvPutRequest, PLAYGROUND_PERMISSIONS,
    PLAYGROUND_PROJECT, PROTOCOL_VERSION, PlaygroundTokenRequest, PlaygroundTokenResponse,
    normalize_permission, permission_granted, valid_project_id,
};
use rusqlite::{Connection, OptionalExtension};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) data_dir: PathBuf,
    pub(crate) apps_dir: PathBuf,
    /// Open per-project connections, created on first use.
    pub(crate) dbs: Arc<Mutex<HashMap<String, Connection>>>,
    pub(crate) auth: Arc<AuthConfig>,
    /// Registry cache: (scanned_at, apps). Manifests change rarely;
    /// a 1s TTL keeps auth checks off the filesystem hot path.
    pub(crate) registry: Arc<Mutex<Option<(std::time::Instant, Vec<AppManifest>)>>>,
    /// Function source cache: path -> (mtime, len, source). Edits
    /// change mtime/len and are picked up on the next request.
    pub(crate) fn_cache: Arc<Mutex<HashMap<PathBuf, (std::time::SystemTime, u64, String)>>>,
    /// Task-engine store (`<data-dir>/system.db`): jobs + runs.
    pub(crate) system_db: Arc<Mutex<Connection>>,
    /// Job ids currently executing (a job never overlaps itself).
    pub(crate) running_jobs: Arc<Mutex<std::collections::HashSet<String>>>,
}

pub(crate) struct AuthConfig {
    pub(crate) enabled: bool,
    master_token: String,
    allowed_hosts: Vec<String>,
}

impl AppState {
    pub(crate) fn with_db<T>(
        &self,
        project: &str,
        f: impl FnOnce(&Connection) -> Result<T, String>,
    ) -> Result<T, (StatusCode, Json<ApiError>)> {
        if !valid_project_id(project) {
            return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
        }
        let mut dbs = self.dbs.lock().expect("db mutex");
        if !dbs.contains_key(project) {
            let dir = self.data_dir.join("projects");
            std::fs::create_dir_all(&dir)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
            let conn = Connection::open(dir.join(format!("{project}.db")))
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS kv (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL,
                    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
                );
                CREATE TABLE IF NOT EXISTS documents (
                    collection TEXT NOT NULL,
                    id TEXT NOT NULL,
                    doc TEXT NOT NULL,
                    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
                    PRIMARY KEY (collection, id)
                );
                CREATE TABLE IF NOT EXISTS files (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    mime TEXT NOT NULL,
                    size INTEGER NOT NULL,
                    created_at INTEGER NOT NULL DEFAULT (unixepoch())
                );",
            )
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
            dbs.insert(project.to_string(), conn);
        }
        f(dbs.get(project).expect("just inserted"))
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e))
    }
}

pub(crate) fn err(status: StatusCode, msg: &str) -> (StatusCode, Json<ApiError>) {
    (
        status,
        Json(ApiError {
            error: msg.to_string(),
        }),
    )
}

// ---------------------------------------------------------------------------
// Auth: master token + per-app capability tokens + Host validation
// ---------------------------------------------------------------------------

/// SHA-256 (FIPS 180-4), small self-contained implementation used only
/// to derive app capability tokens from the master token.
fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (input.len() as u64) * 8;
    let mut msg = input.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(v);
        }
    }
    h.iter().map(|v| format!("{v:08x}")).collect()
}

pub(crate) fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let _ = f.read_exact(&mut buf);
        }
    }
    if buf.iter().all(|b| *b == 0) {
        // Fallback (non-unix): time + pid mixed through SHA-256.
        let seed = format!(
            "{}-{}-{}",
            unix_millis(),
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        return sha256_hex(seed.as_bytes())[..bytes * 2].to_string();
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Load the master token from `<data-dir>/master-token`, generating
/// and persisting one (0600 on unix) on first start.
fn load_master_token(data_dir: &std::path::Path) -> String {
    let path = data_dir.join("master-token");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let existing = existing.trim().to_string();
        if existing.len() >= 32 {
            return existing;
        }
    }
    let token = format!("jm_master_{}", random_hex(32));
    let _ = std::fs::create_dir_all(data_dir);
    if std::fs::write(&path, format!("{token}\n")).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
    token
}

/// Capability token for one app: bound to app id + manifest
/// permission set, so editing permissions rotates the token.
fn app_token(master: &str, manifest: &AppManifest) -> String {
    let mut perms: Vec<String> = manifest
        .permissions
        .iter()
        .map(|p| normalize_permission(p))
        .collect();
    perms.sort();
    perms.dedup();
    let material = format!("{master}\n{}\n{}", manifest.id, perms.join(","));
    format!("jm_app_{}", sha256_hex(material.as_bytes()))
}

/// Synthetic manifest for the Playground sandbox project
/// (`base://playground` in the shell). It is not an installed
/// app and never appears in the registry; it only exists so the
/// auth checks can bind a capability token to the sandbox
/// project with the full data permission set. The token itself
/// is handed out solely via the master-only
/// `POST /api/playground/token` (the shell host keeps it; the
/// playground page never sees any token).
pub(crate) fn playground_manifest() -> AppManifest {
    AppManifest {
        id: PLAYGROUND_PROJECT.to_string(),
        name: "Playground 沙盒".to_string(),
        version: String::new(),
        description: String::new(),
        entry: String::new(),
        permissions: PLAYGROUND_PERMISSIONS.iter().map(|p| p.to_string()).collect(),
        icon: String::new(),
        color: String::new(),
        fetch_hosts: Vec::new(),
        schedules: Vec::new(),
        static_app: false,
        source: "playground".to_string(),
    }
}

/// `POST /api/playground/token` (master only): capability token +
/// approved permissions for the playground sandbox or one
/// installed app, so the shell can proxy Playground API calls
/// with exactly the permissions that project has.
async fn playground_token(
    State(state): State<AppState>,
    Json(req): Json<PlaygroundTokenRequest>,
) -> Result<Json<PlaygroundTokenResponse>, (StatusCode, Json<ApiError>)> {
    if req.project == PLAYGROUND_PROJECT {
        let m = playground_manifest();
        return Ok(Json(PlaygroundTokenResponse {
            token: app_token(&state.auth.master_token, &m),
            permissions: m.permissions.clone(),
            project: req.project,
            is_app: false,
        }));
    }
    let manifest = state
        .effective_manifests()
        .into_iter()
        .find(|m| m.id == req.project)
        .ok_or_else(|| {
            err(
                StatusCode::NOT_FOUND,
                "project 不是已安装 APP（Playground 只能选沙盒或已装 APP 的项目）",
            )
        })?;
    Ok(Json(PlaygroundTokenResponse {
        token: app_token(&state.auth.master_token, &manifest),
        permissions: manifest.permissions.clone(),
        project: req.project,
        is_app: true,
    }))
}

fn token_eq(a: &str, b: &str) -> bool {
    // Lengths are not secret; compare contents in constant time.
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Scan `<apps-dir>/*/manifest.json`. Invalid manifests are skipped.
pub(crate) fn scan_manifests(apps_dir: &std::path::Path) -> Vec<AppManifest> {
    scan_manifests_as(apps_dir, "")
}

/// Like `scan_manifests`, but stamps where the app lives: the repo
/// apps dir is always "builtin" (a package cannot claim otherwise),
/// the user area is "user" unless the manifest says "ai".
pub(crate) fn scan_manifests_as(apps_dir: &std::path::Path, source: &str) -> Vec<AppManifest> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(apps_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let manifest_path = entry.path().join("manifest.json");
        let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        if let Ok(mut m) = serde_json::from_str::<AppManifest>(&raw) {
            if valid_project_id(&m.id) {
                if source == "builtin" {
                    m.source = "builtin".to_string();
                } else if !source.is_empty()
                    && m.source != "ai"
                    && m.source != "user"
                    && m.source != "mcp"
                {
                    m.source = source.to_string();
                }
                out.push(m);
            }
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

impl AppState {
    pub(crate) fn manifests(&self) -> Vec<AppManifest> {
        let mut cache = self.registry.lock().expect("registry mutex");
        if let Some((at, apps)) = cache.as_ref() {
            if at.elapsed() < std::time::Duration::from_secs(1) {
                return apps.clone();
            }
        }
        // Builtin apps (repo apps dir) + user/AI apps (data dir).
        // Builtin wins on id collision: a generated app can never
        // shadow a shipped one (install also refuses collisions).
        let mut apps = scan_manifests_as(&self.apps_dir, "builtin");
        for m in scan_manifests_as(&appgen::user_apps_dir(self), "user") {
            if !apps.iter().any(|a| a.id == m.id) {
                apps.push(m);
            }
        }
        apps.sort_by(|a, b| a.id.cmp(&b.id));
        *cache = Some((std::time::Instant::now(), apps.clone()));
        apps
    }
}

/// Declared permissions, normalized + deduped, manifest order kept.
pub(crate) fn declared_permissions(m: &AppManifest) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in &m.permissions {
        let p = normalize_permission(p);
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Permissions the user has approved for this app. Builtin apps
/// ship with the base and are implicitly approved; user/AI apps
/// only get what an approval record (system.db) grants, intersected
/// with what the current manifest declares — so a new version
/// adding permissions stays denied for the additions until the
/// user re-approves, while previously approved ones keep working.
pub(crate) fn approved_permissions(state: &AppState, m: &AppManifest) -> Vec<String> {
    let declared = declared_permissions(m);
    if m.source == "builtin" || m.source.is_empty() {
        return declared;
    }
    let stored: Option<String> = {
        let db = state.system_db.lock().expect("system db");
        db.query_row(
            "SELECT permissions FROM app_approvals WHERE app_id = ?1",
            [&m.id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten()
    };
    let Some(stored) = stored else {
        return Vec::new();
    };
    let approved: Vec<String> = serde_json::from_str(&stored).unwrap_or_default();
    declared
        .into_iter()
        .filter(|p| approved.contains(p))
        .collect()
}

pub(crate) fn record_approval(state: &AppState, app_id: &str, permissions: &[String]) {
    let db = state.system_db.lock().expect("system db");
    let _ = db.execute(
        "INSERT INTO app_approvals (app_id, permissions, approved_at)
         VALUES (?1, ?2, unixepoch())
         ON CONFLICT(app_id) DO UPDATE SET permissions = ?2, approved_at = unixepoch()",
        rusqlite::params![
            app_id,
            serde_json::to_string(permissions).unwrap_or_else(|_| "[]".into())
        ],
    );
}

pub(crate) fn clear_approval(state: &AppState, app_id: &str) {
    let db = state.system_db.lock().expect("system db");
    let _ = db.execute("DELETE FROM app_approvals WHERE app_id = ?1", [app_id]);
}

pub(crate) fn invalidate_registry(state: &AppState) {
    *state.registry.lock().expect("registry mutex") = None;
}

impl AppState {
    /// Manifests with permissions narrowed to the approved set.
    /// Every auth/permission re-check uses these, and the
    /// capability token is derived from them, so approval changes
    /// rotate the token.
    pub(crate) fn effective_manifests(&self) -> Vec<AppManifest> {
        self.manifests()
            .into_iter()
            .map(|mut m| {
                m.permissions = approved_permissions(self, &m);
                m
            })
            .collect()
    }
}

/// Registry entry for one app, with approval state and its
/// per-app origin URL (derived from the request Host so the port
/// and any allowed custom domain carry over).
pub(crate) fn app_info(state: &AppState, m: &AppManifest, headers: &HeaderMap) -> AppInfo {
    let declared = declared_permissions(m);
    let approved = approved_permissions(state, m);
    let pending: Vec<String> = declared
        .iter()
        .filter(|p| !approved.contains(p))
        .cloned()
        .collect();
    let approval_state = if pending.is_empty() {
        "approved"
    } else if approved.is_empty() {
        "pending"
    } else {
        "partial"
    };
    AppInfo {
        entry_url: app_origin_url(&m.id, headers),
        built: app_web_root(state, &m.id).is_some(),
        id: m.id.clone(),
        name: m.name.clone(),
        version: m.version.clone(),
        description: m.description.clone(),
        entry: m.entry.clone(),
        permissions: declared,
        icon: m.icon.clone(),
        color: m.color.clone(),
        source: if m.source.is_empty() {
            "builtin".to_string()
        } else {
            m.source.clone()
        },
        fetch_hosts: m.fetch_hosts.clone(),
        approved_permissions: approved,
        pending_permissions: pending,
        approval_state: approval_state.to_string(),
    }
}

async fn app_registry(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Json<AppRegistryResponse> {
    let apps = state
        .manifests()
        .iter()
        .map(|m| app_info(&state, m, &headers))
        .collect();
    Json(AppRegistryResponse { apps })
}

/// Host validation against DNS rebinding: only loopback names or
/// explicitly allowed hosts may talk to the daemon.
/// Split a Host header into (lowercase name, port if present).
pub(crate) fn parse_host(headers: &HeaderMap) -> Option<(String, Option<u16>)> {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok())?;
    if let Some(rest) = host.strip_prefix('[') {
        // [::1]:8787
        let (name, tail) = rest.split_once(']')?;
        let port = tail.strip_prefix(':').and_then(|p| p.parse().ok());
        return Some((name.to_ascii_lowercase(), port));
    }
    match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty() => {
            Some((name.to_ascii_lowercase(), port.parse().ok()))
        }
        _ => Some((host.to_ascii_lowercase(), None)),
    }
}

/// The app label of a per-app origin host: `bitable.localhost`
/// (or `bitable.<allowed-domain>`) -> Some("bitable"). Chromium
/// resolves *.localhost to loopback itself (verified in CEF), so
/// no DNS or hosts-file setup is needed locally; a server
/// deployment needs wildcard DNS for its domain.
pub(crate) fn app_host_label(name: &str, allowed: &[String]) -> Option<String> {
    let label = name
        .strip_suffix(".localhost")
        .map(str::to_string)
        .or_else(|| {
            allowed.iter().find_map(|domain| {
                name.strip_suffix(&format!(".{domain}"))
                    .map(str::to_string)
            })
        })?;
    if !label.contains('.') && valid_project_id(&label) {
        Some(label)
    } else {
        None
    }
}

/// Absolute origin URL for one app, based on how the caller
/// reached the daemon (loopback -> `<app>.localhost`, custom
/// allowed domain -> `<app>.<domain>`).
pub(crate) fn app_origin_url(app: &str, headers: &HeaderMap) -> String {
    let (name, port) = parse_host(headers).unwrap_or_else(|| ("127.0.0.1".into(), Some(8787)));
    let base = if name == "127.0.0.1" || name == "::1" || name == "localhost" {
        "localhost".to_string()
    } else if let Some(label) = name.strip_suffix(".localhost") {
        let _ = label;
        "localhost".to_string()
    } else {
        // Strip an existing app label so entry URLs are stable no
        // matter which app origin the registry was fetched from.
        match name.split_once('.') {
            Some((_, rest)) if rest.contains('.') => rest.to_string(),
            _ => name.clone(),
        }
    };
    match port {
        Some(port) => format!("http://{app}.{base}:{port}/"),
        None => format!("http://{app}.{base}/"),
    }
}

fn host_allowed(headers: &HeaderMap, allowed: &[String]) -> bool {
    let Some((name, _)) = parse_host(headers) else {
        return false;
    };
    matches!(name.as_str(), "127.0.0.1" | "localhost" | "::1")
        || name.ends_with(".localhost")
        || allowed.iter().any(|a| a.eq_ignore_ascii_case(&name))
        || app_host_label(&name, allowed).is_some()
}

/// Per-app origin routing: on `<app>.localhost:<port>` every
/// non-API path serves that app (root = its index), so the app
/// page, its assets and its same-origin API calls all live on an
/// origin no other app shares. API/health paths pass through to
/// the normal routes (token auth unchanged). Draft previews get
/// their own origin too (`<draft-id>.localhost`).
async fn app_origin(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let Some((name, _)) = parse_host(req.headers()) else {
        return next.run(req).await;
    };
    let Some(label) = app_host_label(&name, &state.auth.allowed_hosts) else {
        return next.run(req).await;
    };
    let path = req.uri().path().to_string();
    if path.starts_with("/api/") || path == "/health" {
        return next.run(req).await;
    }
    if label.starts_with("draft-") {
        return match appgen::preview(State(state), Path(label)).await {
            Ok(resp) => resp,
            Err(e) => e.into_response(),
        };
    }
    // Tolerate the old mount prefix inside the app origin (built
    // frontends may reference /apps/<id>/assets/...).
    let rest = path
        .strip_prefix(&format!("/apps/{label}/"))
        .map(|r| format!("/{r}"))
        .unwrap_or(path);
    match serve_app_file(&state, &label, &rest) {
        Ok(resp) => resp,
        Err(e) => e.into_response(),
    }
}

async fn host_guard(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if host_allowed(req.headers(), &state.auth.allowed_hosts) {
        next.run(req).await
    } else {
        err(StatusCode::FORBIDDEN, "host not allowed").into_response()
    }
}

pub(crate) fn request_token(req: &Request) -> Option<String> {
    if let Some(auth) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(t) = auth.strip_prefix("Bearer ") {
            return Some(t.trim().to_string());
        }
    }
    // ?token= for file URLs loaded via <img> etc.
    req.uri().query().and_then(|q| {
        q.split('&')
            .find_map(|pair| pair.strip_prefix("token=").map(|t| t.to_string()))
    })
}

/// Auth + permission re-check for the data API. Path shape:
/// /api/projects/{project}/(kv|collections|files|jobs)/...
async fn data_auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if !state.auth.enabled {
        return next.run(req).await;
    }
    let segments: Vec<&str> = req
        .uri()
        .path()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let (project, required) = match segments.as_slice() {
        ["api", "projects", project, kind, ..] => {
            let required = match *kind {
                "kv" => "data.kv",
                "collections" => "data.collections",
                "files" => "files",
                "jobs" => "tasks",
                _ => return err(StatusCode::NOT_FOUND, "not found").into_response(),
            };
            (*project, required)
        }
        _ => return err(StatusCode::NOT_FOUND, "not found").into_response(),
    };
    let Some(token) = request_token(&req) else {
        return err(StatusCode::UNAUTHORIZED, "missing capability token").into_response();
    };
    if token_eq(&token, &state.auth.master_token) {
        return next.run(req).await;
    }
    // App token: must belong to the app whose id == project, and the
    // manifest must declare the required permission. Draft (preview)
    // manifests count for auth but are not in the registry.
    let mut manifests = state.effective_manifests();
    manifests.extend(appgen::draft_manifests(&state));
    manifests.push(playground_manifest());
    for m in &manifests {
        if token_eq(&token, &app_token(&state.auth.master_token, m)) {
            if m.id != project {
                return err(
                    StatusCode::FORBIDDEN,
                    "app token may only access its own project",
                )
                .into_response();
            }
            if !permission_granted(&m.permissions, required) {
                return err(
                    StatusCode::FORBIDDEN,
                    "permission not declared in app manifest",
                )
                .into_response();
            }
            return next.run(req).await;
        }
    }
    err(StatusCode::UNAUTHORIZED, "invalid token").into_response()
}

/// Who a request token belongs to.
pub(crate) enum Caller {
    Master,
    App(AppManifest),
    Invalid,
}

pub(crate) fn authenticate(state: &AppState, token: &str) -> Caller {
    if token_eq(token, &state.auth.master_token) {
        return Caller::Master;
    }
    let mut manifests = state.effective_manifests();
    manifests.extend(appgen::draft_manifests(state));
    manifests.push(playground_manifest());
    for m in manifests {
        if token_eq(token, &app_token(&state.auth.master_token, &m)) {
            return Caller::App(m);
        }
    }
    Caller::Invalid
}

/// Auth + permission re-check for the AI gateway (`/api/ai/*`):
/// master token, or an app token whose manifest declares `ai.chat`.
/// Unlike data routes there is no project binding — the gateway is
/// a shared base capability, gated purely by the permission.
async fn ai_auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if !state.auth.enabled {
        return next.run(req).await;
    }
    let Some(token) = request_token(&req) else {
        return err(StatusCode::UNAUTHORIZED, "missing capability token").into_response();
    };
    match authenticate(&state, &token) {
        Caller::Master => next.run(req).await,
        Caller::App(m) if permission_granted(&m.permissions, "ai.chat") => next.run(req).await,
        Caller::App(_) => err(
            StatusCode::FORBIDDEN,
            "permission ai.chat not declared in app manifest",
        )
        .into_response(),
        Caller::Invalid => err(StatusCode::UNAUTHORIZED, "invalid token").into_response(),
    }
}

// ---------------------------------------------------------------------------
// AI gateway: daemon-held model config, OpenAI-compatible upstream
// ---------------------------------------------------------------------------

pub(crate) struct AiConfig {
    pub(crate) base_url: String,
    pub(crate) model: String,
    pub(crate) api_key: String,
    pub(crate) timeout_secs: u64,
}

fn env_first(names: &[&str]) -> Option<String> {
    names
        .iter()
        .filter_map(|n| std::env::var(n).ok())
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
}

/// Load model config: `<data-dir>/ai.json` first, env overrides.
/// Read per request so editing the file takes effect without a
/// daemon restart. Returns None when base_url/model are missing
/// or the base URL is not http(s).
pub(crate) fn load_ai_config(data_dir: &std::path::Path) -> Option<AiConfig> {
    let mut base_url = String::new();
    let mut model = String::new();
    let mut api_key = String::new();
    let mut timeout_secs: u64 = 60;
    if let Ok(raw) = std::fs::read_to_string(data_dir.join("ai.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            let get = |k: &str| {
                v.get(k)
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            };
            base_url = get("base_url");
            model = get("model");
            api_key = get("api_key");
            if let Some(t) = v.get("timeout_secs").and_then(|x| x.as_u64()) {
                timeout_secs = t;
            }
        }
    }
    if let Some(v) = env_first(&["JM_AI_BASE_URL", "AI_BASE_URL"]) {
        base_url = v;
    }
    if let Some(v) = env_first(&["JM_AI_MODEL", "AI_MODEL"]) {
        model = v;
    }
    if let Some(v) = env_first(&["JM_AI_API_KEY", "AI_API_KEY"]) {
        api_key = v;
    }
    if let Some(v) = env_first(&["JM_AI_TIMEOUT_SECS"]) {
        if let Ok(t) = v.parse::<u64>() {
            timeout_secs = t;
        }
    }
    let base_url = base_url.trim_end_matches('/').to_string();
    if model.is_empty() || !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return None;
    }
    Some(AiConfig {
        base_url,
        model,
        api_key,
        timeout_secs: timeout_secs.clamp(5, 600),
    })
}

fn ai_origin(base_url: &str) -> String {
    let (scheme, rest) = base_url.split_once("://").unwrap_or(("http", base_url));
    let host = rest.split('/').next().unwrap_or(rest);
    // Strip any userinfo; origin must never carry credentials.
    let host = host.rsplit('@').next().unwrap_or(host);
    format!("{scheme}://{host}")
}

fn ai_provider_hint(origin: Option<&str>) -> String {
    match origin {
        None => "未配置".into(),
        Some(o) if o.contains("11434") || o.contains("ollama") => "Ollama 本地模型".into(),
        Some(o) if o.contains("deepseek") => "DeepSeek".into(),
        Some(o) if o.contains("siliconflow") => "SiliconFlow".into(),
        Some(o) if o.contains("openai.com") => "OpenAI".into(),
        Some(_) => "OpenAI 兼容接口".into(),
    }
}

async fn ai_status(State(state): State<AppState>) -> Json<AiStatusResponse> {
    match load_ai_config(&state.data_dir) {
        Some(cfg) => {
            let origin = ai_origin(&cfg.base_url);
            Json(AiStatusResponse {
                configured: true,
                model: Some(cfg.model),
                provider_hint: ai_provider_hint(Some(&origin)),
                base_url_origin: Some(origin),
                has_api_key: !cfg.api_key.is_empty(),
            })
        }
        None => Json(AiStatusResponse {
            configured: false,
            model: None,
            base_url_origin: None,
            has_api_key: false,
            provider_hint: ai_provider_hint(None),
        }),
    }
}

fn ai_env_override() -> bool {
    env_first(&["JM_AI_BASE_URL", "AI_BASE_URL"]).is_some()
        || env_first(&["JM_AI_MODEL", "AI_MODEL"]).is_some()
        || env_first(&["JM_AI_API_KEY", "AI_API_KEY"]).is_some()
}

/// Raw `<data-dir>/ai.json` fields (no env merge), for the
/// settings form prefill. The key itself is never returned.
fn read_ai_file(data_dir: &std::path::Path) -> (String, String, String, u64) {
    let mut timeout_secs: u64 = 60;
    let Ok(raw) = std::fs::read_to_string(data_dir.join("ai.json")) else {
        return (String::new(), String::new(), String::new(), timeout_secs);
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return (String::new(), String::new(), String::new(), timeout_secs);
    };
    let get = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    if let Some(t) = v.get("timeout_secs").and_then(|x| x.as_u64()) {
        timeout_secs = t;
    }
    (get("base_url"), get("model"), get("api_key"), timeout_secs)
}

fn ai_config_response(data_dir: &std::path::Path) -> AiConfigResponse {
    let (base_url, model, api_key, _) = read_ai_file(data_dir);
    AiConfigResponse {
        configured: load_ai_config(data_dir).is_some(),
        base_url,
        model,
        has_api_key: !api_key.is_empty(),
        env_override: ai_env_override(),
    }
}

/// `GET /api/ai/config` (master only): settings-form prefill.
async fn ai_config_get(State(state): State<AppState>) -> Json<AiConfigResponse> {
    Json(ai_config_response(&state.data_dir))
}

/// `POST /api/ai/config` (master only): write `<data-dir>/ai.json`
/// (0600 on Unix). Empty api_key keeps the previously saved key.
/// Takes effect on the next request (config is read per request).
async fn ai_config_post(
    State(state): State<AppState>,
    Json(req): Json<AiConfigRequest>,
) -> Result<Json<AiConfigResponse>, (StatusCode, Json<ApiError>)> {
    let base_url = req.base_url.trim().trim_end_matches('/').to_string();
    let model = req.model.trim().to_string();
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "base_url 须以 http:// 或 https:// 开头（如 http://127.0.0.1:11434/v1）",
        ));
    }
    if model.is_empty() || model.len() > 200 {
        return Err(err(StatusCode::BAD_REQUEST, "model 不能为空"));
    }
    let (_, _, old_key, timeout_secs) = read_ai_file(&state.data_dir);
    let api_key = if req.api_key.trim().is_empty() {
        old_key
    } else {
        req.api_key.trim().to_string()
    };
    let body = serde_json::json!({
        "base_url": base_url,
        "model": model,
        "api_key": api_key,
        "timeout_secs": timeout_secs,
    });
    let _ = std::fs::create_dir_all(&state.data_dir);
    let path = state.data_dir.join("ai.json");
    std::fs::write(&path, format!("{}\n", serde_json::to_string_pretty(&body).unwrap()))
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("写入 ai.json 失败：{e}"),
            )
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(Json(ai_config_response(&state.data_dir)))
}

pub(crate) const AI_NOT_CONFIGURED: &str = "AI 网关尚未配置模型：请在启动器「设置」里填写模型，或在 daemon 数据目录的 ai.json 填写 \
    base_url/model/api_key，或设置环境变量 JM_AI_BASE_URL/JM_AI_MODEL/JM_AI_API_KEY 后重试\
    （支持 OpenAI 兼容接口与本地 Ollama，如 http://127.0.0.1:11434/v1）";

async fn ai_chat(
    State(state): State<AppState>,
    Json(req): Json<AiChatRequest>,
) -> Result<Json<AiChatResponse>, (StatusCode, Json<ApiError>)> {
    if req.messages.is_empty() || req.messages.len() > 64 {
        return Err(err(StatusCode::BAD_REQUEST, "messages 数量须在 1..=64"));
    }
    let mut total_chars = 0usize;
    for m in &req.messages {
        if !matches!(m.role.as_str(), "system" | "user" | "assistant") {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "message role 只能是 system/user/assistant",
            ));
        }
        let n = m.content.chars().count();
        if n == 0 || n > 60_000 {
            return Err(err(StatusCode::BAD_REQUEST, "message content 为空或过长"));
        }
        total_chars += n;
    }
    if total_chars > 120_000 {
        return Err(err(StatusCode::BAD_REQUEST, "messages 总长超限"));
    }
    let temperature = req.temperature.unwrap_or(0.3);
    if !(0.0..=2.0).contains(&temperature) {
        return Err(err(StatusCode::BAD_REQUEST, "temperature 须在 0..=2"));
    }
    let max_tokens = req.max_tokens.unwrap_or(1024);
    if max_tokens == 0 || max_tokens > 8192 {
        return Err(err(StatusCode::BAD_REQUEST, "max_tokens 须在 1..=8192"));
    }
    let Some(cfg) = load_ai_config(&state.data_dir) else {
        return Err(err(StatusCode::SERVICE_UNAVAILABLE, AI_NOT_CONFIGURED));
    };
    let model = cfg.model.clone();
    let payload = serde_json::json!({
        "model": cfg.model,
        "messages": req.messages,
        "temperature": temperature,
        "max_tokens": max_tokens,
        "stream": false,
    });
    let result = tokio::task::spawn_blocking(move || ai_upstream(&cfg, &payload)).await;
    match result {
        Ok(Ok(content)) => Ok(Json(AiChatResponse { content, model })),
        Ok(Err((status, msg))) => Err(err(status, &msg)),
        Err(e) => Err(err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("AI 网关内部错误：{e}"),
        )),
    }
}

/// Blocking upstream call (spawn_blocking). Errors are explicit:
/// 504 on timeout, 502 on connect/upstream/parse failure. The API
/// key is only ever sent to the configured upstream.
pub(crate) fn ai_upstream(
    cfg: &AiConfig,
    payload: &serde_json::Value,
) -> Result<String, (StatusCode, String)> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(cfg.timeout_secs)))
        .http_status_as_error(false)
        .build()
        .into();
    let url = format!("{}/chat/completions", cfg.base_url);
    let mut request = agent.post(&url).header("Content-Type", "application/json");
    if !cfg.api_key.is_empty() {
        request = request.header("Authorization", format!("Bearer {}", cfg.api_key));
    }
    let mut resp = request.send_json(payload).map_err(|e| {
        let msg = e.to_string();
        if msg.to_ascii_lowercase().contains("timeout") || msg.contains("timed out") {
            (
                StatusCode::GATEWAY_TIMEOUT,
                format!(
                    "AI 接口请求超时（{} 秒），请检查模型响应速度或网络",
                    cfg.timeout_secs
                ),
            )
        } else {
            (StatusCode::BAD_GATEWAY, format!("无法连接 AI 服务：{msg}"))
        }
    })?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    if !(200..300).contains(&status) {
        let detail = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| body.chars().take(240).collect());
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("AI 接口返回异常（HTTP {status}）：{detail}"),
        ));
    }
    let parsed: serde_json::Value = serde_json::from_str(&body).map_err(|_| {
        (
            StatusCode::BAD_GATEWAY,
            "AI 接口返回了无法解析的响应".to_string(),
        )
    })?;
    let content = parsed
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"));
    let text = match content {
        Some(serde_json::Value::String(s)) => s.trim().to_string(),
        // Some providers return content as an array of parts.
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("")
            .trim()
            .to_string(),
        _ => String::new(),
    };
    if text.is_empty() {
        return Err((
            StatusCode::BAD_GATEWAY,
            "AI 接口未返回有效文本内容".to_string(),
        ));
    }
    Ok(text)
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        protocol: PROTOCOL_VERSION,
    })
}

async fn kv_list(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Result<Json<KvListResponse>, (StatusCode, Json<ApiError>)> {
    let keys = state.with_db(&project, |conn| {
        let mut stmt = conn
            .prepare("SELECT key FROM kv ORDER BY key")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    })?;
    Ok(Json(KvListResponse { project, keys }))
}

async fn kv_get(
    State(state): State<AppState>,
    Path((project, key)): Path<(String, String)>,
) -> Result<Json<KvEntry>, (StatusCode, Json<ApiError>)> {
    let raw = state.with_db(&project, |conn| {
        conn.query_row("SELECT value FROM kv WHERE key = ?1", [&key], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .map_err(|e| e.to_string())
    })?;
    match raw {
        Some(raw) => Ok(Json(KvEntry {
            project,
            key,
            value: serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null),
        })),
        None => Err(err(StatusCode::NOT_FOUND, "key not found")),
    }
}

async fn kv_put(
    State(state): State<AppState>,
    Path((project, key)): Path<(String, String)>,
    Json(req): Json<KvPutRequest>,
) -> Result<Json<KvEntry>, (StatusCode, Json<ApiError>)> {
    let raw = req.value.to_string();
    state.with_db(&project, |conn| {
        conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = ?2, updated_at = unixepoch()",
            rusqlite::params![key, raw],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })?;
    Ok(Json(KvEntry {
        project,
        key,
        value: req.value,
    }))
}

async fn kv_delete(
    State(state): State<AppState>,
    Path((project, key)): Path<(String, String)>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    let deleted = state.with_db(&project, |conn| {
        conn.execute("DELETE FROM kv WHERE key = ?1", [&key])
            .map_err(|e| e.to_string())
    })?;
    if deleted == 0 {
        Err(err(StatusCode::NOT_FOUND, "key not found"))
    } else {
        Ok(StatusCode::NO_CONTENT)
    }
}

// ---------------------------------------------------------------------------
// Document collections (generic; apps map domain objects onto these)
// ---------------------------------------------------------------------------

fn check_collection(collection: &str) -> Result<(), (StatusCode, Json<ApiError>)> {
    if valid_project_id(collection) {
        Ok(())
    } else {
        Err(err(StatusCode::BAD_REQUEST, "invalid collection name"))
    }
}

async fn docs_list(
    State(state): State<AppState>,
    Path((project, collection)): Path<(String, String)>,
) -> Result<Json<CollectionListResponse>, (StatusCode, Json<ApiError>)> {
    check_collection(&collection)?;
    let documents = state.with_db(&project, |conn| {
        let mut stmt = conn
            .prepare("SELECT doc FROM documents WHERE collection = ?1 ORDER BY updated_at, id")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([&collection], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.map(|r| {
            r.map_err(|e| e.to_string())
                .map(|raw| serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null))
        })
        .collect::<Result<Vec<_>, _>>()
    })?;
    Ok(Json(CollectionListResponse {
        project,
        collection,
        documents,
    }))
}

async fn doc_get(
    State(state): State<AppState>,
    Path((project, collection, id)): Path<(String, String, String)>,
) -> Result<Json<DocumentResponse>, (StatusCode, Json<ApiError>)> {
    check_collection(&collection)?;
    let raw = state.with_db(&project, |conn| {
        conn.query_row(
            "SELECT doc FROM documents WHERE collection = ?1 AND id = ?2",
            rusqlite::params![collection, id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| e.to_string())
    })?;
    match raw {
        Some(raw) => Ok(Json(DocumentResponse {
            project,
            collection,
            id,
            document: serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null),
        })),
        None => Err(err(StatusCode::NOT_FOUND, "document not found")),
    }
}

pub(crate) fn upsert_doc(
    state: &AppState,
    project: &str,
    collection: &str,
    id: &str,
    document: &serde_json::Value,
) -> Result<(), (StatusCode, Json<ApiError>)> {
    let raw = document.to_string();
    state.with_db(project, |conn| {
        conn.execute(
            "INSERT INTO documents (collection, id, doc) VALUES (?1, ?2, ?3)
             ON CONFLICT(collection, id) DO UPDATE SET doc = ?3, updated_at = unixepoch()",
            rusqlite::params![collection, id, raw],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
}

async fn doc_put(
    State(state): State<AppState>,
    Path((project, collection, id)): Path<(String, String, String)>,
    Json(document): Json<serde_json::Value>,
) -> Result<Json<DocumentResponse>, (StatusCode, Json<ApiError>)> {
    check_collection(&collection)?;
    upsert_doc(&state, &project, &collection, &id, &document)?;
    Ok(Json(DocumentResponse {
        project,
        collection,
        id,
        document,
    }))
}

async fn doc_create(
    State(state): State<AppState>,
    Path((project, collection)): Path<(String, String)>,
    Json(document): Json<serde_json::Value>,
) -> Result<(StatusCode, Json<DocumentResponse>), (StatusCode, Json<ApiError>)> {
    check_collection(&collection)?;
    let id = document
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("doc-{}", unix_millis()));
    upsert_doc(&state, &project, &collection, &id, &document)?;
    Ok((
        StatusCode::CREATED,
        Json(DocumentResponse {
            project,
            collection,
            id,
            document,
        }),
    ))
}

async fn doc_delete(
    State(state): State<AppState>,
    Path((project, collection, id)): Path<(String, String, String)>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    check_collection(&collection)?;
    let deleted = state.with_db(&project, |conn| {
        conn.execute(
            "DELETE FROM documents WHERE collection = ?1 AND id = ?2",
            rusqlite::params![collection, id],
        )
        .map_err(|e| e.to_string())
    })?;
    if deleted == 0 {
        Err(err(StatusCode::NOT_FOUND, "document not found"))
    } else {
        Ok(StatusCode::NO_CONTENT)
    }
}

pub(crate) fn unix_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Files (per-project, stored under <data-dir>/projects/<project>-files/)
// ---------------------------------------------------------------------------

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    // Minimal standard-alphabet decoder; uploads arrive as data URLs.
    let mut table = [255u8; 256];
    for (i, c) in b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
        .iter()
        .enumerate()
    {
        table[*c as usize] = i as u8;
    }
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for &b in input.as_bytes() {
        if b == b'=' || b.is_ascii_whitespace() {
            continue;
        }
        let v = table[b as usize];
        if v == 255 {
            return None;
        }
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

fn mime_for(name: &str, fallback: &str) -> String {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "txt" | "md" => "text/plain; charset=utf-8",
        "json" => "application/json",
        _ => fallback,
    }
    .to_string()
}

async fn file_upload(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<FileUploadRequest>,
) -> Result<(StatusCode, Json<FileResponse>), (StatusCode, Json<ApiError>)> {
    if !valid_project_id(&project) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
    }
    let (mime_hint, b64) = match req.data.split_once(',') {
        Some((head, rest)) if head.starts_with("data:") => (
            head.trim_start_matches("data:")
                .split(';')
                .next()
                .unwrap_or("application/octet-stream")
                .to_string(),
            rest,
        ),
        _ => ("application/octet-stream".to_string(), req.data.as_str()),
    };
    let bytes =
        decode_base64(b64).ok_or_else(|| err(StatusCode::BAD_REQUEST, "invalid base64 data"))?;
    let mime = mime_for(&req.name, &mime_hint);
    let safe_name: String = req
        .name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let id = format!("{}-{}", unix_millis(), safe_name);
    let dir = state
        .data_dir
        .join("projects")
        .join(format!("{project}-files"));
    std::fs::create_dir_all(&dir)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    std::fs::write(dir.join(&id), &bytes)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let size = bytes.len() as u64;
    state.with_db(&project, |conn| {
        conn.execute(
            "INSERT INTO files (id, name, mime, size) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![id, req.name, mime, size as i64],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })?;
    Ok((
        StatusCode::CREATED,
        Json(FileResponse {
            url: format!("/api/projects/{project}/files/{id}"),
            id,
            name: req.name,
            size,
            mime,
        }),
    ))
}

async fn file_get(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Result<Response, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(&project) || id.contains('/') || id.contains("..") {
        return Err(err(StatusCode::BAD_REQUEST, "invalid file id"));
    }
    let meta = state.with_db(&project, |conn| {
        conn.query_row("SELECT name, mime FROM files WHERE id = ?1", [&id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .optional()
        .map_err(|e| e.to_string())
    })?;
    let Some((_name, mime)) = meta else {
        return Err(err(StatusCode::NOT_FOUND, "file not found"));
    };
    let path = state
        .data_dir
        .join("projects")
        .join(format!("{project}-files"))
        .join(&id);
    let bytes =
        std::fs::read(&path).map_err(|_| err(StatusCode::NOT_FOUND, "file content missing"))?;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .body(Body::from(bytes))
        .expect("response"))
}

// ---------------------------------------------------------------------------
// Static app hosting: /apps/<app_id>/... -> <apps-dir>/<app_id>/dist/...
// ---------------------------------------------------------------------------

fn redirect_to_app_origin(app: &str, rest: &str, headers: &HeaderMap) -> Response {
    let base = app_origin_url(app, headers);
    let location = format!("{}{}", base, rest.trim_start_matches('/'));
    Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, location)
        .body(Body::empty())
        .expect("response")
}

/// Legacy shared-origin mount: never serve (and never inject a
/// token) here — bounce to the app's own origin.
async fn app_static(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app, rest)): Path<(String, String)>,
) -> Response {
    let _ = state;
    redirect_to_app_origin(&app, &rest, &headers)
}

async fn app_root(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(app): Path<String>,
) -> Response {
    let _ = state;
    redirect_to_app_origin(&app, "", &headers)
}

/// Legacy preview mount: bounce to the draft's own origin.
async fn preview_redirect(
    headers: HeaderMap,
    Path(draft_id): Path<String>,
) -> Response {
    redirect_to_app_origin(&draft_id, "", &headers)
}

/// Web root for an app: `dist/` when built; for zero-build apps
/// (manifest `"static": true`) the app directory itself. None =
/// not built / not servable. Registry `built` uses the same rule.
fn app_web_root(state: &AppState, app: &str) -> Option<PathBuf> {
    let is_static = state
        .manifests()
        .into_iter()
        .any(|m| m.id == app && m.static_app);
    for base in [&state.apps_dir, &appgen::user_apps_dir(state)] {
        let app_dir = base.join(app);
        let dist = app_dir.join("dist");
        if dist.join("index.html").is_file() {
            return Some(dist);
        }
        if is_static && app_dir.join("index.html").is_file() {
            return Some(app_dir);
        }
    }
    None
}

fn serve_app_file(
    state: &AppState,
    app: &str,
    rest: &str,
) -> Result<Response, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(app) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid app id"));
    }
    let rel = rest.trim_start_matches('/');
    // Never serve the manifest or backend function sources, even
    // for static apps whose web root is the app directory.
    if rel == "manifest.json" || rel == "functions" || rel.starts_with("functions/") {
        return Err(err(StatusCode::NOT_FOUND, "not found"));
    }
    let dist = app_web_root(state, app)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "app not built (missing dist/)"))?;
    let dist_canon = dist
        .canonicalize()
        .map_err(|_| err(StatusCode::NOT_FOUND, "app not built (missing dist/)"))?;
    let candidate = if rel.is_empty() {
        dist_canon.join("index.html")
    } else {
        dist_canon.join(rel)
    };
    // SPA fallback: unknown paths without a file extension serve index.html.
    let file = match candidate.canonicalize() {
        Ok(c) if c.starts_with(&dist_canon) && c.is_file() => c,
        _ if !rel.contains('.') => dist_canon.join("index.html"),
        _ => return Err(err(StatusCode::NOT_FOUND, "not found")),
    };
    let mut bytes = std::fs::read(&file).map_err(|_| err(StatusCode::NOT_FOUND, "not found"))?;
    // Inject the app's capability token into its entry page so the
    // frontend can call the data API. Only index.html gets it; the
    // token is bound to this app id + manifest permissions.
    if state.auth.enabled && file.file_name().and_then(|n| n.to_str()) == Some("index.html") {
        if let Some(m) = state
            .effective_manifests()
            .into_iter()
            .find(|m| m.id == app)
        {
            let token = app_token(&state.auth.master_token, &m);
            let perms: Vec<String> = m.permissions.clone();
            let inject = format!(
                "<script>window.__JM_APP__={{appId:{:?},project:{:?},token:{:?},permissions:{:?}}};</script>",
                m.id, m.id, token, perms
            );
            let html = String::from_utf8_lossy(&bytes).into_owned();
            let html = match html.rfind("</head>") {
                Some(i) => format!("{}{}{}", &html[..i], inject, &html[i..]),
                None => format!("{inject}{html}"),
            };
            bytes = html.into_bytes();
        }
    }
    let mime = mime_for(&file.to_string_lossy(), "application/octet-stream");
    let mime = match file.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8".to_string(),
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8".to_string(),
        Some("css") => "text/css; charset=utf-8".to_string(),
        Some("webmanifest") => "application/manifest+json".to_string(),
        Some("ico") => "image/x-icon".to_string(),
        Some("woff2") => "font/woff2".to_string(),
        Some("woff") => "font/woff".to_string(),
        _ => mime,
    };
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "no-cache");
    // AI-generated / MCP-submitted apps run under a restrictive
    // CSP (no external loads, same-origin connect only) — see
    // appgen.rs / mcp.rs trust model.
    let is_ai = state
        .manifests()
        .into_iter()
        .any(|m| m.id == app && (m.source == "ai" || m.source == "mcp"));
    if is_ai {
        builder = builder.header("content-security-policy", appgen::AI_APP_CSP);
    }
    Ok(builder.body(Body::from(bytes)).expect("response"))
}

struct Config {
    addr: String,
    pub(crate) data_dir: PathBuf,
    pub(crate) apps_dir: PathBuf,
    allowed_hosts: Vec<String>,
    auth_enabled: bool,
}

fn config() -> Config {
    let mut cfg = Config {
        addr: std::env::var("JM_DAEMON_ADDR").unwrap_or_else(|_| "127.0.0.1:8787".into()),
        data_dir: jm_contracts::default_data_dir(),
        apps_dir: PathBuf::from(std::env::var("JM_APPS_DIR").unwrap_or_else(|_| "apps".into())),
        allowed_hosts: std::env::var("JM_ALLOWED_HOSTS")
            .map(|v| {
                v.split(',')
                    .map(|h| h.trim().to_ascii_lowercase())
                    .filter(|h| !h.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        auth_enabled: true,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" => cfg.addr = args.next().expect("--addr needs a value"),
            "--data-dir" => {
                cfg.data_dir = PathBuf::from(args.next().expect("--data-dir needs a value"))
            }
            "--apps-dir" => {
                cfg.apps_dir = PathBuf::from(args.next().expect("--apps-dir needs a value"))
            }
            "--allowed-hosts" => {
                let v = args.next().expect("--allowed-hosts needs a value");
                cfg.allowed_hosts = v
                    .split(',')
                    .map(|h| h.trim().to_ascii_lowercase())
                    .filter(|h| !h.is_empty())
                    .collect();
            }
            "--no-auth" => cfg.auth_enabled = false,
            "--help" | "-h" => {
                println!(
                    "jm-daemon [--addr host:port] [--data-dir path] [--apps-dir path] \
                     [--allowed-hosts a,b] [--no-auth]"
                );
                std::process::exit(0);
            }
            other => {
                eprintln!("unknown argument: {other} (try --help)");
                std::process::exit(2);
            }
        }
    }
    cfg
}

#[tokio::main]
async fn main() {
    let cfg = config();
    let master_token = load_master_token(&cfg.data_dir);
    // AI config discoverability: drop an example next to where the
    // real ai.json goes, and warn if the real one is world-readable
    // (it holds the API key).
    let _ = std::fs::create_dir_all(&cfg.data_dir);
    let example = cfg.data_dir.join("ai.example.json");
    if !example.exists() {
        let _ = std::fs::write(
            &example,
            "{\n  \"base_url\": \"http://127.0.0.1:11434/v1\",\n  \"model\": \"qwen2.5:7b\",\n  \"api_key\": \"\",\n  \"timeout_secs\": 60\n}\n",
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(cfg.data_dir.join("ai.json")) {
            if meta.permissions().mode() & 0o077 != 0 {
                eprintln!(
                    "warning: {} is group/world-readable; it holds the AI API key, chmod 600 it",
                    cfg.data_dir.join("ai.json").display()
                );
            }
        }
    }
    let ai_state = match load_ai_config(&cfg.data_dir) {
        Some(ai) => format!("configured (model {})", ai.model),
        None => "not configured".to_string(),
    };
    let state = AppState {
        data_dir: cfg.data_dir.clone(),
        apps_dir: cfg.apps_dir.clone(),
        dbs: Arc::new(Mutex::new(HashMap::new())),
        auth: Arc::new(AuthConfig {
            enabled: cfg.auth_enabled,
            master_token,
            allowed_hosts: cfg.allowed_hosts.clone(),
        }),
        registry: Arc::new(Mutex::new(None)),
        fn_cache: Arc::new(Mutex::new(HashMap::new())),
        system_db: Arc::new(Mutex::new(tasks::init_system_db(&cfg.data_dir))),
        running_jobs: Arc::new(Mutex::new(std::collections::HashSet::new())),
    };
    // Task engine: recover from downtime/crash (missed runs are
    // skipped, never replayed), sync manifest schedules, then run
    // the 1s scheduler loop alongside the HTTP server.
    tasks::recover(&state);
    tasks::sync_manifest_jobs(&state);
    tokio::spawn(tasks::scheduler_loop(state.clone()));
    let data = Router::new()
        .route("/api/projects/{project}/kv", get(kv_list))
        .route(
            "/api/projects/{project}/kv/{key}",
            get(kv_get).put(kv_put).delete(kv_delete),
        )
        .route(
            "/api/projects/{project}/collections/{collection}",
            get(docs_list).post(doc_create),
        )
        .route(
            "/api/projects/{project}/collections/{collection}/{id}",
            get(doc_get).put(doc_put).delete(doc_delete),
        )
        .route("/api/projects/{project}/files", post(file_upload))
        .route("/api/projects/{project}/files/{id}", get(file_get))
        .route(
            "/api/projects/{project}/jobs",
            get(tasks::jobs_list).post(tasks::jobs_create),
        )
        .route(
            "/api/projects/{project}/jobs/{id}",
            get(tasks::jobs_get).delete(tasks::jobs_delete),
        )
        .route(
            "/api/projects/{project}/jobs/{id}/run",
            post(tasks::jobs_run),
        )
        .route(
            "/api/projects/{project}/jobs/{id}/runs",
            get(tasks::jobs_runs),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            data_auth,
        ));
    let functions = Router::new()
        .route(
            "/api/projects/{project}/fn/{*path}",
            axum::routing::any(functions::fn_dispatch),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            functions::fn_auth,
        ));
    let ai = Router::new()
        .route("/api/ai/status", get(ai_status))
        .route("/api/ai/chat", post(ai_chat))
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), ai_auth));
    let appgen_routes = Router::new()
        .route("/api/apps/generate", post(appgen::generate))
        .route("/api/apps/drafts/{draft_id}/install", post(appgen::install))
        .route(
            "/api/apps/drafts/{draft_id}",
            axum::routing::delete(appgen::discard),
        )
        .route("/api/apps/{app_id}/rollback", post(appgen::rollback))
        .route("/api/apps/import", post(install::import_app))
        .route("/api/apps/{app_id}/approve", post(install::approve_app))
        .route(
            "/api/apps/{app_id}/uninstall",
            post(install::uninstall_app),
        )
        .route("/api/ai/config", get(ai_config_get).post(ai_config_post))
        .route("/api/playground/token", post(playground_token))
        .route("/api/jobs", get(tasks::jobs_all))
        .route("/api/mcp/call", post(mcp::mcp_call))
        .route("/api/mcp/status", get(mcp::mcp_status))
        .route("/api/mcp/config", post(mcp::mcp_config))
        .route(
            "/api/mcp/pending/{id}/{decision}",
            post(mcp::mcp_pending_decision),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            appgen::master_auth,
        ));
    let app = Router::new()
        .route("/health", get(health))
        .route("/api/apps", get(app_registry))
        .merge(appgen_routes)
        .route("/apps-preview/{draft_id}", get(preview_redirect))
        .route("/apps-preview/{draft_id}/", get(preview_redirect))
        .merge(data)
        .merge(functions)
        .merge(ai)
        .route("/apps/{app}", get(app_root))
        .route("/apps/{app}/", get(app_root))
        .route("/apps/{app}/{*rest}", get(app_static))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            app_origin,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            host_guard,
        ))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(&cfg.addr)
        .await
        .unwrap_or_else(|e| panic!("bind {}: {e}", cfg.addr));
    println!(
        "jm-daemon {} listening on http://{} (data dir: {}, apps dir: {}, auth: {}, ai: {})",
        env!("CARGO_PKG_VERSION"),
        cfg.addr,
        cfg.data_dir.display(),
        cfg.apps_dir.display(),
        if cfg.auth_enabled {
            "on"
        } else {
            "OFF (--no-auth)"
        },
        ai_state
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .expect("serve");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    fn manifest(id: &str, perms: &[&str]) -> AppManifest {
        AppManifest {
            id: id.into(),
            name: id.into(),
            version: String::new(),
            description: String::new(),
            entry: "index.html".into(),
            permissions: perms.iter().map(|s| s.to_string()).collect(),
            icon: String::new(),
            color: String::new(),
            fetch_hosts: Vec::new(),
            schedules: Vec::new(),
            static_app: false,
            source: String::new(),
        }
    }

    #[test]
    fn static_manifest_flag_parses() {
        let m: AppManifest = serde_json::from_str(
            r#"{"id":"notes","name":"笔记","static":true,"permissions":["data.collections"]}"#,
        )
        .expect("manifest");
        assert!(m.static_app);
        let m: AppManifest =
            serde_json::from_str(r#"{"id":"bitable","name":"多维表格"}"#).expect("manifest");
        assert!(!m.static_app);
    }

    #[test]
    fn app_token_binds_id_and_permissions() {
        let a = app_token(
            "master",
            &manifest("bitable", &["data.collections", "files"]),
        );
        // Permission order and legacy names do not change the token.
        let b = app_token("master", &manifest("bitable", &["files", "collections"]));
        assert_eq!(a, b);
        // Different app or permission set -> different token.
        assert_ne!(
            a,
            app_token("master", &manifest("notes", &["data.collections", "files"]))
        );
        assert_ne!(
            a,
            app_token("master", &manifest("bitable", &["data.collections"]))
        );
        assert_ne!(
            a,
            app_token(
                "other-master",
                &manifest("bitable", &["data.collections", "files"])
            )
        );
    }

    #[test]
    fn host_validation() {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, "127.0.0.1:8787".parse().unwrap());
        assert!(host_allowed(&h, &[]));
        h.insert(header::HOST, "evil.example.com".parse().unwrap());
        assert!(!host_allowed(&h, &[]));
        assert!(host_allowed(&h, &["evil.example.com".to_string()]));
        h.insert(header::HOST, "localhost:8787".parse().unwrap());
        assert!(host_allowed(&h, &[]));
        assert!(!host_allowed(&HeaderMap::new(), &[]));
    }

    #[test]
    fn ai_origin_strips_path_and_userinfo() {
        assert_eq!(
            ai_origin("http://127.0.0.1:11434/v1"),
            "http://127.0.0.1:11434"
        );
        assert_eq!(
            ai_origin("https://user:secret@api.example.com/v1/"),
            "https://api.example.com"
        );
        assert_eq!(
            ai_provider_hint(Some("http://127.0.0.1:11434")),
            "Ollama 本地模型"
        );
        assert_eq!(ai_provider_hint(None), "未配置");
    }

    #[test]
    fn registry_scan_skips_invalid() {
        let dir = std::env::temp_dir().join(format!("jm-registry-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("good")).unwrap();
        std::fs::create_dir_all(dir.join("bad")).unwrap();
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        std::fs::write(
            dir.join("good/manifest.json"),
            r#"{"id":"good","name":"Good","permissions":["kv"]}"#,
        )
        .unwrap();
        std::fs::write(dir.join("bad/manifest.json"), "not json").unwrap();
        let apps = scan_manifests(&dir);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "good");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
