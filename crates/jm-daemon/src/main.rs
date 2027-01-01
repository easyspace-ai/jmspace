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
//!   --single-domain       JM_SINGLE_DOMAIN=1 serve apps at /apps/<id>/
//!                         on the apex origin (no wildcard DNS needed;
//!                         all apps share one origin — see
//!                         docs/deploy-daemon.md for the trade-off)
//!   --public-url <url>    JM_PUBLIC_URL   public base URL behind a
//!                         reverse proxy, for app entry URLs
//!   --no-auth                             DISABLE auth (dev escape hatch)
//!
//! Management console: `/console` (master-token login -> HttpOnly
//! session cookie + CSRF), hosted by the daemon itself so server
//! deployments need no shell. See console.rs.
//!
//! AI gateway: model config lives in `<data-dir>/ai.json`
//! (`{"base_url","model","api_key","timeout_secs"}`, keep it 0600)
//! or env JM_AI_BASE_URL / JM_AI_MODEL / JM_AI_API_KEY /
//! JM_AI_TIMEOUT_SECS (env wins; AI_* names also accepted). Any
//! OpenAI-compatible endpoint works, including local Ollama
//! (http://127.0.0.1:11434/v1). The key never leaves the daemon:
//! apps call POST /api/ai/chat with their capability token and
//! must declare the `ai.chat` manifest permission. Named model
//! profiles, SSE streaming (`/api/ai/chat/stream`) and per-call
//! usage accounting live in ai.rs.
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
//! End-user auth (per project, Appwrite-style; see auth.rs):
//! email+password accounts (argon2id, admin/member, first user is
//! admin) with revocable hashed sessions. Off by default; when a
//! project enables `require_auth` (manifest flag or Console
//! switch), data/fn/ai calls must also carry a user session.
//!
//! API keys (per project, see apikeys.rs): `jm_key_…` server-side
//! credentials with a scope subset and optional expiry, created in
//! the Console, plaintext shown once, hash stored, revocable with
//! immediate effect. A key bypasses its project's `require_auth`
//! user gate (machine credential) but never its project binding
//! or scopes; key management stays Console/master only.
//!
//! Collections support field query (where/orderBy/limit/offset/
//! count, bound parameters only) and FTS5 full-text search
//! (trigram tokenizer; see query.rs for the Chinese trade-off).
//!
//! Data isolation: one SQLite file per project under
//! `<data-dir>/projects/<project>.db`.
//!
//! Messaging (messaging.rs): outbound webhooks (project
//! subscriptions to document/kv/user/task events, HMAC-signed,
//! retried with backoff, SSRF-checked) and SMTP email sending
//! (`mail.send` permission, `{{var}}` templates, send log).
//!
//! Observability (logs.rs): HTTP requests, function `base.log`,
//! task outcomes, MCP audit, auth and backup events land in one
//! ring-retained `logs` table in system.db, queryable from the
//! Console log page / `GET /api/logs` (master only; the app SDK
//! has no log access).

mod ai;
mod apikeys;
mod appgen;
mod auth;
mod backup;
mod console;
mod forks;
mod functions;
mod install;
mod logs;
mod mcp;
mod messaging;
mod oauth;
mod query;
mod realtime;
mod security;
mod store;
mod tasks;
mod webdav;

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use jm_contracts::{
    AiChatRequest, AiChatResponse, AiConfigRequest, AiConfigResponse, AiStatusResponse, ApiError,
    AppInfo, AppManifest, AppRegistryResponse, CollectionListResponse, DocumentResponse,
    FileResponse, FileUploadRequest, HealthResponse, KvEntry, KvListResponse, KvPutRequest,
    PLAYGROUND_PERMISSIONS, PLAYGROUND_PROJECT, PROTOCOL_VERSION, PlaygroundTokenRequest,
    PlaygroundTokenResponse, normalize_permission, permission_granted, valid_project_id,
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
    /// Per-project connection pools, created on first use
    /// (night slice 26: was one global Mutex<Connection> map,
    /// serializing every project behind the slowest query).
    pub(crate) dbs: Arc<Mutex<HashMap<String, Arc<DbPool>>>>,
    /// Read side held for the duration of every `with_db` call;
    /// the write side is taken only while a project DB file is
    /// being swapped/deleted (backup restore, uninstall), so no
    /// request can open a half-swapped file.
    pub(crate) db_gate: Arc<std::sync::RwLock<()>>,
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
    /// Unified observability log sink (logs.rs): non-blocking,
    /// batched into system.db by a writer thread.
    pub(crate) logs: logs::LogSink,
    /// Realtime SSE hub (realtime.rs): change events + replay ring.
    pub(crate) realtime: realtime::RealtimeHub,
    /// API rate limiter (security.rs): IP/project/credential
    /// fixed-window budgets.
    pub(crate) rate_limiter: Arc<security::RateLimiter>,
}

pub(crate) struct AuthConfig {
    pub(crate) enabled: bool,
    master_token: String,
    allowed_hosts: Vec<String>,
    /// Single-domain fallback: serve apps at `/apps/<id>/` on the
    /// apex origin instead of per-app subdomains (for servers
    /// without wildcard DNS). All apps then share one origin —
    /// see docs/deploy-daemon.md for the token risk trade-off.
    pub(crate) single_domain: bool,
    /// Public base URL (e.g. https://base.example.com) used to
    /// build app entry URLs behind a reverse proxy.
    pub(crate) public_url: Option<String>,
    /// Exact origins allowed CORS access (empty = no CORS
    /// headers at all; see security.rs).
    pub(crate) cors_origins: Vec<String>,
    pub(crate) rate_limits: security::RateLimits,
}

/// One project's SQLite connection pool (max 8 connections).
/// WAL mode lets readers run in parallel; writers still
/// serialize inside SQLite, but a slow field query no longer
/// blocks every other project (or reader) behind a global lock.
pub(crate) struct DbPool {
    path: PathBuf,
    inner: Mutex<DbPoolInner>,
    available: std::sync::Condvar,
    /// Serializes hot-path writers in-process. SQLite allows
    /// one writer anyway; queuing here is cheaper than ten
    /// connections colliding into busy-timeout backoff
    /// (measured: doc upsert throughput fell 4x without it).
    write_lock: Mutex<()>,
}

struct DbPoolInner {
    idle: Vec<Connection>,
    created: usize,
}

fn db_pool_max() -> usize {
    std::env::var("JM_DB_POOL_MAX")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| (1..=32).contains(n))
        .unwrap_or(8)
}

fn open_project_conn(path: &std::path::Path) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    // WAL + NORMAL: commits no longer fsync the whole journal
    // per write (the old rollback-journal/FULL defaults capped
    // doc upserts near 1k/s); durability window is the WAL
    // checkpoint, the standard local-BaaS trade-off (same as
    // logs.rs). busy_timeout absorbs writer contention inside
    // the pool instead of surfacing SQLITE_BUSY.
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA busy_timeout=5000;
         PRAGMA wal_autocheckpoint=10000;
         PRAGMA journal_size_limit=67108864;
         PRAGMA cache_size=-64000;
         PRAGMA mmap_size=268435456;
         PRAGMA temp_store=MEMORY;",
    )
    .map_err(|e| e.to_string())?;
    Ok(conn)
}

impl DbPool {
    fn checkout(&self) -> Result<Connection, String> {
        let mut inner = self.inner.lock().expect("db pool");
        loop {
            if let Some(conn) = inner.idle.pop() {
                return Ok(conn);
            }
            if inner.created < db_pool_max() {
                inner.created += 1;
                drop(inner);
                return open_project_conn(&self.path).inspect_err(|_| {
                    let mut inner = self.inner.lock().expect("db pool");
                    inner.created -= 1;
                    self.available.notify_one();
                });
            }
            inner = self.available.wait(inner).expect("db pool");
        }
    }

    fn checkin(&self, conn: Connection) {
        let mut inner = self.inner.lock().expect("db pool");
        inner.idle.push(conn);
        self.available.notify_one();
    }

    /// Drop idle connections (last close checkpoints the WAL).
    fn drain(&self) {
        let mut inner = self.inner.lock().expect("db pool");
        inner.created -= inner.idle.len();
        inner.idle.clear();
    }
}

impl AppState {
    fn pool(&self, project: &str) -> Result<Arc<DbPool>, (StatusCode, Json<ApiError>)> {
        if let Some(pool) = self.dbs.lock().expect("db mutex").get(project) {
            return Ok(pool.clone());
        }
        let dir = self.data_dir.join("projects");
        std::fs::create_dir_all(&dir)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
        let path = dir.join(format!("{project}.db"));
        let conn = open_project_conn(&path)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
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
                );
                CREATE TABLE IF NOT EXISTS users (
                    id TEXT PRIMARY KEY,
                    email TEXT NOT NULL UNIQUE,
                    password_hash TEXT NOT NULL,
                    role TEXT NOT NULL DEFAULT 'member',
                    disabled INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
                );
                CREATE TABLE IF NOT EXISTS user_sessions (
                    id_hash TEXT PRIMARY KEY,
                    user_id TEXT NOT NULL REFERENCES users(id),
                    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                    expires_at INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS auth_tokens (
                    id_hash TEXT PRIMARY KEY,
                    user_id TEXT NOT NULL REFERENCES users(id),
                    purpose TEXT NOT NULL,
                    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                    expires_at INTEGER NOT NULL,
                    used_at INTEGER
                );
                CREATE TABLE IF NOT EXISTS oauth_identities (
                    provider TEXT NOT NULL,
                    subject TEXT NOT NULL,
                    user_id TEXT NOT NULL REFERENCES users(id),
                    email TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                    last_login_at INTEGER NOT NULL DEFAULT (unixepoch()),
                    PRIMARY KEY (provider, subject)
                );
                CREATE TABLE IF NOT EXISTS invite_codes (
                    id TEXT PRIMARY KEY,
                    code_hash TEXT NOT NULL UNIQUE,
                    note TEXT NOT NULL DEFAULT '',
                    max_uses INTEGER NOT NULL DEFAULT 1,
                    uses INTEGER NOT NULL DEFAULT 0,
                    expires_at INTEGER,
                    revoked INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL DEFAULT (unixepoch())
                );",
        )
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
        // List ordering index: docs_list orders by
        // (collection, updated_at, id); the PK only covers
        // (collection, id), so large collections sorted per call.
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_documents_list
                ON documents(collection, updated_at, id);",
        )
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
        // Auth email verification column (added later): migrate
        // existing project DBs; pre-existing users count as
        // verified so an upgrade never locks anyone out.
        let has_verified: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('users') WHERE name = 'email_verified_at'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        if !has_verified {
            let _ = conn.execute_batch(
                "ALTER TABLE users ADD COLUMN email_verified_at INTEGER;
                 UPDATE users SET email_verified_at = created_at;",
            );
        }
        // FTS5 index (query.rs): creates the table and
        // backfills legacy/restored DBs whose index is missing
        // or out of sync.
        query::ensure_schema(&conn).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
        let pool = Arc::new(DbPool {
            path,
            inner: Mutex::new(DbPoolInner {
                idle: vec![conn],
                created: 1,
            }),
            available: std::sync::Condvar::new(),
            write_lock: Mutex::new(()),
        });
        let mut dbs = self.dbs.lock().expect("db mutex");
        Ok(dbs.entry(project.to_string()).or_insert(pool).clone())
    }

    pub(crate) fn with_db<T>(
        &self,
        project: &str,
        f: impl FnOnce(&Connection) -> Result<T, String>,
    ) -> Result<T, (StatusCode, Json<ApiError>)> {
        self.with_db_inner(project, false, f)
    }

    /// `with_db` for hot-path mutations: takes the pool write
    /// lock so concurrent writers queue in-process.
    pub(crate) fn with_db_write<T>(
        &self,
        project: &str,
        f: impl FnOnce(&Connection) -> Result<T, String>,
    ) -> Result<T, (StatusCode, Json<ApiError>)> {
        self.with_db_inner(project, true, f)
    }

    fn with_db_inner<T>(
        &self,
        project: &str,
        write: bool,
        f: impl FnOnce(&Connection) -> Result<T, String>,
    ) -> Result<T, (StatusCode, Json<ApiError>)> {
        if !valid_project_id(project) {
            return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
        }
        let _gate = self.db_gate.read().expect("db gate");
        let pool = self.pool(project)?;
        let _write_guard = if write {
            Some(pool.write_lock.lock().expect("db write lock"))
        } else {
            None
        };
        let conn = pool
            .checkout()
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
        let result = f(&conn);
        pool.checkin(conn);
        result.map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e))
    }

    /// Evict a project's pool before its DB file is swapped or
    /// deleted. The returned guard holds the write gate: all
    /// in-flight `with_db` calls finish first and new ones wait
    /// until the caller drops the guard after the file swap.
    pub(crate) fn evict_db(&self, project: &str) -> std::sync::RwLockWriteGuard<'_, ()> {
        let gate = self.db_gate.write().expect("db gate");
        if let Some(pool) = self.dbs.lock().expect("db mutex").remove(project) {
            pool.drain();
        }
        gate
    }
}

pub(crate) fn err(status: StatusCode, msg: &str) -> (StatusCode, Json<ApiError>) {
    (
        status,
        Json(ApiError {
            error: msg.to_string(),
            code: None,
        }),
    )
}

/// Like `err`, with a machine-readable code clients react to
/// (e.g. "auth_required" -> the app shows its login gate).
pub(crate) fn err_code(status: StatusCode, msg: &str, code: &str) -> (StatusCode, Json<ApiError>) {
    (
        status,
        Json(ApiError {
            error: msg.to_string(),
            code: Some(code.to_string()),
        }),
    )
}

// ---------------------------------------------------------------------------
// Auth: master token + per-app capability tokens + Host validation
// ---------------------------------------------------------------------------

/// SHA-256 (FIPS 180-4), small self-contained implementation used only
/// to derive app capability tokens from the master token.
pub(crate) fn sha256_hex(input: &[u8]) -> String {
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
        permissions: PLAYGROUND_PERMISSIONS
            .iter()
            .map(|p| p.to_string())
            .collect(),
        icon: String::new(),
        color: String::new(),
        fetch_hosts: Vec::new(),
        schedules: Vec::new(),
        static_app: false,
        source: "playground".to_string(),
        origin: String::new(),
        require_auth: false,
        ai_profiles: Vec::new(),
        public_functions: Vec::new(),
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

pub(crate) fn token_eq(a: &str, b: &str) -> bool {
    // Constant time including length: compare SHA-256 digests
    // (fixed 64 hex chars) with a branch-free fold, so neither
    // content nor length leaks through timing.
    let (ha, hb) = (sha256_hex(a.as_bytes()), sha256_hex(b.as_bytes()));
    ha.bytes()
        .zip(hb.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// File ids are single path components generated by the daemon
/// (`<millis>-<sanitized name>`). Anything else — separators
/// (including Windows `\`), drive/absolute forms, dot segments —
/// is rejected before the id ever reaches a filesystem join.
pub(crate) fn valid_file_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 255
        && id != "."
        && id != ".."
        && id
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Scan `<apps-dir>/*/manifest.json`. Invalid manifests are skipped.
pub(crate) fn scan_manifests(apps_dir: &std::path::Path) -> Vec<AppManifest> {
    scan_manifests_as(apps_dir, "")
}

/// Like `scan_manifests`, but stamps where the app lives: the repo
/// apps dir is always "builtin" (a package cannot claim otherwise),
/// the user area keeps the daemon-stamped install source
/// ("user"/"ai"/"mcp"/"store"/"url"/"github"; install funnel
/// overwrites whatever the package claimed).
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
                    && !matches!(
                        m.source.as_str(),
                        "ai" | "user" | "mcp" | "store" | "url" | "github"
                    )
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
        entry_url: app_origin_url_for(state, &m.id, headers),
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
        origin: m.origin.clone(),
        fetch_hosts: m.fetch_hosts.clone(),
        approved_permissions: approved,
        pending_permissions: pending,
        approval_state: approval_state.to_string(),
        require_auth: auth::require_auth(state, &m.id),
        ai_profiles: m.ai_profiles.clone(),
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
            allowed
                .iter()
                .find_map(|domain| name.strip_suffix(&format!(".{domain}")).map(str::to_string))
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
pub(crate) fn app_origin_url_for(state: &AppState, app: &str, headers: &HeaderMap) -> String {
    if state.auth.single_domain {
        if let Some(public) = &state.auth.public_url {
            return format!("{}/apps/{app}/", public.trim_end_matches('/'));
        }
        let (name, port) = parse_host(headers).unwrap_or_else(|| ("127.0.0.1".into(), Some(8787)));
        return match port {
            Some(port) => format!("http://{name}:{port}/apps/{app}/"),
            None => format!("http://{name}/apps/{app}/"),
        };
    }
    if let Some(public) = &state.auth.public_url {
        // https://base.example.com -> https://<app>.base.example.com
        if let Some((scheme, host)) = public.trim_end_matches('/').split_once("://") {
            return format!("{scheme}://{app}.{host}/");
        }
    }
    app_origin_url(app, headers)
}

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
    if path.starts_with("/api/")
        || path == "/health"
        || path.starts_with("/console")
        || path.starts_with("/auth/")
    {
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
                "backups" => "data.backup",
                "webhooks" => "webhooks",
                "mail" => "mail.send",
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
    // API key: project-bound + scope-checked; bypasses the
    // require_auth user gate (machine credential, see apikeys.rs).
    match apikeys::authenticate_key(&state, &token) {
        apikeys::KeyAuth::Ok(info) => {
            return match apikeys::authorize_project_key(&state, &info, project, required) {
                Ok(()) => next.run(req).await,
                Err(e) => e.into_response(),
            };
        }
        apikeys::KeyAuth::Invalid(msg) => {
            return err(StatusCode::UNAUTHORIZED, msg).into_response();
        }
        apikeys::KeyAuth::NotAKey => {}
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
            // require_auth projects additionally need a logged-in
            // end user (master token above bypasses this gate).
            if let Err(e) = auth::enforce_user(&state, project, req.headers()) {
                return e.into_response();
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
async fn ai_auth(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    if !state.auth.enabled {
        req.extensions_mut().insert(ai::AiCaller::Anonymous);
        return next.run(req).await;
    }
    let Some(token) = request_token(&req) else {
        return err(StatusCode::UNAUTHORIZED, "missing capability token").into_response();
    };
    // API key with ai.chat scope (bypasses require_auth, see apikeys.rs).
    match apikeys::authenticate_key(&state, &token) {
        apikeys::KeyAuth::Ok(info) => {
            return match apikeys::authorize_ai_key(&state, &info) {
                Ok(()) => {
                    req.extensions_mut().insert(ai::AiCaller::ApiKey {
                        project: info.project.clone(),
                    });
                    next.run(req).await
                }
                Err(e) => e.into_response(),
            };
        }
        apikeys::KeyAuth::Invalid(msg) => {
            return err(StatusCode::UNAUTHORIZED, msg).into_response();
        }
        apikeys::KeyAuth::NotAKey => {}
    }
    match authenticate(&state, &token) {
        Caller::Master => {
            req.extensions_mut().insert(ai::AiCaller::Master);
            next.run(req).await
        }
        Caller::App(m) if permission_granted(&m.permissions, "ai.chat") => {
            if let Err(e) = auth::enforce_user(&state, &m.id, req.headers()) {
                return e.into_response();
            }
            req.extensions_mut().insert(ai::AiCaller::App {
                id: m.id.clone(),
                ai_profiles: m.ai_profiles.clone(),
            });
            next.run(req).await
        }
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
    let (profiles, default_profile) = ai::load_profiles(&state.data_dir);
    let names: Vec<String> = profiles.iter().map(|p| p.name.clone()).collect();
    match profiles.iter().find(|p| p.name == default_profile) {
        Some(p) => {
            let origin = ai_origin(&p.cfg.base_url);
            Json(AiStatusResponse {
                configured: true,
                model: Some(p.cfg.model.clone()),
                provider_hint: ai_provider_hint(Some(&origin)),
                base_url_origin: Some(origin),
                has_api_key: !p.cfg.api_key.is_empty(),
                default_profile,
                profiles: names,
            })
        }
        None => Json(AiStatusResponse {
            configured: false,
            model: None,
            base_url_origin: None,
            has_api_key: false,
            provider_hint: ai_provider_hint(None),
            default_profile,
            profiles: names,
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

/// Saved named profiles from ai.json (raw, keys included) for
/// config read/write. Response shaping strips the keys.
fn read_ai_profiles(data_dir: &std::path::Path) -> (Vec<jm_contracts::AiProfileConfig>, String) {
    let mut profiles = Vec::new();
    let mut default_profile = "default".to_string();
    if let Ok(raw) = std::fs::read_to_string(data_dir.join("ai.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(d) = v.get("default_profile").and_then(|x| x.as_str()) {
                if !d.trim().is_empty() {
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
                    profiles.push(jm_contracts::AiProfileConfig {
                        name: get("name"),
                        base_url: get("base_url"),
                        model: get("model"),
                        api_key: get("api_key"),
                        has_api_key: false,
                    });
                }
            }
        }
    }
    (profiles, default_profile)
}

fn ai_config_response(data_dir: &std::path::Path) -> AiConfigResponse {
    let (base_url, model, api_key, _) = read_ai_file(data_dir);
    let (profiles, default_profile) = read_ai_profiles(data_dir);
    AiConfigResponse {
        configured: !ai::load_profiles(data_dir).0.is_empty(),
        base_url,
        model,
        has_api_key: !api_key.is_empty(),
        env_override: ai_env_override(),
        profiles: profiles
            .into_iter()
            .map(|mut p| {
                p.has_api_key = !p.api_key.is_empty();
                p.api_key = String::new();
                p
            })
            .collect(),
        default_profile,
    }
}

/// `GET /api/ai/config` (master only): settings-form prefill.
async fn ai_config_get(State(state): State<AppState>) -> Json<AiConfigResponse> {
    Json(ai_config_response(&state.data_dir))
}

/// `POST /api/ai/config` (master only): write `<data-dir>/ai.json`
/// (0600 on Unix). Empty api_key keeps the previously saved key
/// (per profile too). `profiles: None` leaves saved profiles
/// untouched; `default_profile` picks the default. Takes effect
/// on the next request (config is read per request).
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
    let (saved_profiles, saved_default) = read_ai_profiles(&state.data_dir);
    let profiles = match &req.profiles {
        None => saved_profiles.clone(),
        Some(list) => {
            if list.len() > 16 {
                return Err(err(StatusCode::BAD_REQUEST, "AI profile 最多 16 个"));
            }
            let mut out = Vec::new();
            for p in list {
                let name = p.name.trim().to_string();
                let p_url = p.base_url.trim().trim_end_matches('/').to_string();
                let p_model = p.model.trim().to_string();
                if name.is_empty()
                    || name == "default"
                    || out
                        .iter()
                        .any(|x: &jm_contracts::AiProfileConfig| x.name == name)
                {
                    return Err(err(
                        StatusCode::BAD_REQUEST,
                        "AI profile 名称须非空、唯一且不能叫 default",
                    ));
                }
                if !(p_url.starts_with("http://") || p_url.starts_with("https://"))
                    || p_model.is_empty()
                {
                    return Err(err(
                        StatusCode::BAD_REQUEST,
                        &format!("AI profile「{name}」的 base_url/model 不完整"),
                    ));
                }
                let key = if p.api_key.trim().is_empty() {
                    saved_profiles
                        .iter()
                        .find(|x| x.name == name)
                        .map(|x| x.api_key.clone())
                        .unwrap_or_default()
                } else {
                    p.api_key.trim().to_string()
                };
                out.push(jm_contracts::AiProfileConfig {
                    name,
                    base_url: p_url,
                    model: p_model,
                    api_key: key,
                    has_api_key: false,
                });
            }
            out
        }
    };
    let default_profile = req
        .default_profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&saved_default)
        .to_string();
    if default_profile != "default" && !profiles.iter().any(|p| p.name == default_profile) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            &format!("默认 AI profile「{default_profile}」不存在"),
        ));
    }
    let body = serde_json::json!({
        "base_url": base_url,
        "model": model,
        "api_key": api_key,
        "timeout_secs": timeout_secs,
        "default_profile": default_profile,
        "profiles": profiles.iter().map(|p| serde_json::json!({
            "name": p.name, "base_url": p.base_url,
            "model": p.model, "api_key": p.api_key,
        })).collect::<Vec<_>>(),
    });
    let _ = std::fs::create_dir_all(&state.data_dir);
    let path = state.data_dir.join("ai.json");
    std::fs::write(
        &path,
        format!("{}\n", serde_json::to_string_pretty(&body).unwrap()),
    )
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
    logs::emit(
        &state,
        "info",
        "console",
        None,
        "AI 模型配置已更新",
        serde_json::json!({ "model": model, "profiles": profiles.len() }),
    );
    Ok(Json(ai_config_response(&state.data_dir)))
}

pub(crate) const AI_NOT_CONFIGURED: &str = "AI 网关尚未配置模型：请在启动器「设置」里填写模型，或在 daemon 数据目录的 ai.json 填写 \
    base_url/model/api_key，或设置环境变量 JM_AI_BASE_URL/JM_AI_MODEL/JM_AI_API_KEY 后重试\
    （支持 OpenAI 兼容接口与本地 Ollama，如 http://127.0.0.1:11434/v1）";

/// Shared chat-request validation; returns (temperature, max_tokens).
pub(crate) fn validate_ai_chat(
    req: &AiChatRequest,
) -> Result<(f64, u32), (StatusCode, Json<ApiError>)> {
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
    Ok((temperature, max_tokens))
}

async fn ai_chat(
    State(state): State<AppState>,
    axum::extract::Extension(caller): axum::extract::Extension<ai::AiCaller>,
    Json(req): Json<AiChatRequest>,
) -> Result<Json<AiChatResponse>, (StatusCode, Json<ApiError>)> {
    let (temperature, max_tokens) = validate_ai_chat(&req)?;
    let profile = ai::resolve_profile(&state, &caller, req.profile.as_deref())?;
    let prompt_text = req
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let model = profile.cfg.model.clone();
    let payload = serde_json::json!({
        "model": profile.cfg.model,
        "messages": req.messages,
        "temperature": temperature,
        "max_tokens": max_tokens,
        "stream": false,
    });
    let cfg = profile.cfg;
    let started = std::time::Instant::now();
    let result = tokio::task::spawn_blocking(move || ai_upstream(&cfg, &payload)).await;
    let latency_ms = started.elapsed().as_millis() as i64;
    let record = |ok: bool, error: &str, usage: ai::TokenUsage| {
        ai::record_usage(
            &state,
            &ai::UsageRecord {
                caller: &caller,
                profile: &profile.name,
                model: &model,
                stream: false,
                ok,
                error,
                usage,
                latency_ms,
            },
        );
    };
    match result {
        Ok(Ok(up)) => {
            let usage = up.usage.unwrap_or(ai::TokenUsage {
                prompt: ai::estimate_tokens(&prompt_text),
                completion: ai::estimate_tokens(&up.content),
                from_upstream: false,
            });
            record(true, "", usage);
            Ok(Json(AiChatResponse {
                content: up.content,
                model,
            }))
        }
        Ok(Err((status, msg))) => {
            record(false, &msg, ai::TokenUsage::default());
            Err(err(status, &msg))
        }
        Err(e) => {
            let msg = format!("AI 网关内部错误：{e}");
            record(false, &msg, ai::TokenUsage::default());
            Err(err(StatusCode::INTERNAL_SERVER_ERROR, &msg))
        }
    }
}

/// Non-streaming upstream result: reply text + provider usage
/// when the response carried one.
pub(crate) struct AiUpstreamResult {
    pub(crate) content: String,
    pub(crate) usage: Option<ai::TokenUsage>,
}

/// Blocking upstream call (spawn_blocking). Errors are explicit:
/// 504 on timeout, 502 on connect/upstream/parse failure. The API
/// key is only ever sent to the configured upstream.
pub(crate) fn ai_upstream(
    cfg: &AiConfig,
    payload: &serde_json::Value,
) -> Result<AiUpstreamResult, (StatusCode, String)> {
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
    let body = resp
        .body_mut()
        .with_config()
        .limit(8 * 1024 * 1024)
        .read_to_string()
        .unwrap_or_default();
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
    Ok(AiUpstreamResult {
        usage: ai::usage_from_upstream(&parsed),
        content: text,
    })
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        protocol: PROTOCOL_VERSION,
    })
}

/// Optional list paging (`?limit=&offset=`). Absent limit keeps
/// the historical full-list behaviour (apps like bitable load
/// whole collections); present limit is capped so a list call
/// can never accidentally stream 100k documents (slice 26).
#[derive(serde::Deserialize, Default)]
struct ListPaging {
    limit: Option<i64>,
    offset: Option<i64>,
}

impl ListPaging {
    fn sql(&self) -> Result<(i64, i64), (StatusCode, Json<ApiError>)> {
        let limit = self.limit.unwrap_or(-1);
        let offset = self.offset.unwrap_or(0);
        if limit != -1 && !(1..=10_000).contains(&limit) {
            return Err(err(StatusCode::BAD_REQUEST, "limit must be 1..=10000"));
        }
        if offset < 0 {
            return Err(err(StatusCode::BAD_REQUEST, "offset must be >= 0"));
        }
        Ok((limit, offset))
    }
}

async fn kv_list(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(paging): Query<ListPaging>,
) -> Result<Json<KvListResponse>, (StatusCode, Json<ApiError>)> {
    let (limit, offset) = paging.sql()?;
    let keys = state.with_db(&project, |conn| {
        let mut stmt = conn
            .prepare_cached("SELECT key FROM kv ORDER BY key LIMIT ?1 OFFSET ?2")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(rusqlite::params![limit, offset], |row| {
                row.get::<_, String>(0)
            })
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
        conn.prepare_cached("SELECT value FROM kv WHERE key = ?1")
            .map_err(|e| e.to_string())?
            .query_row([&key], |row| row.get::<_, String>(0))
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

/// Write one KV entry and publish the realtime event. Every KV
/// writer (data API, console, functions, MCP) goes through here
/// so subscribers never miss a change.
pub(crate) fn kv_set(
    state: &AppState,
    project: &str,
    key: &str,
    value: &serde_json::Value,
    origin: Option<&str>,
) -> Result<(), (StatusCode, Json<ApiError>)> {
    let raw = value.to_string();
    state.with_db_write(project, |conn| {
        conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = ?2, updated_at = unixepoch()",
            rusqlite::params![key, raw],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })?;
    realtime::publish_kv(state, project, key, Some(value), origin);
    Ok(())
}

pub(crate) fn kv_remove(
    state: &AppState,
    project: &str,
    key: &str,
    origin: Option<&str>,
) -> Result<bool, (StatusCode, Json<ApiError>)> {
    let deleted = state.with_db_write(project, |conn| {
        conn.execute("DELETE FROM kv WHERE key = ?1", [key])
            .map_err(|e| e.to_string())
    })?;
    if deleted > 0 {
        realtime::publish_kv(state, project, key, None, origin);
    }
    Ok(deleted > 0)
}

async fn kv_put(
    State(state): State<AppState>,
    Path((project, key)): Path<(String, String)>,
    headers: HeaderMap,
    Json(req): Json<KvPutRequest>,
) -> Result<Json<KvEntry>, (StatusCode, Json<ApiError>)> {
    let origin = realtime::client_origin(&headers);
    kv_set(&state, &project, &key, &req.value, origin.as_deref())?;
    Ok(Json(KvEntry {
        project,
        key,
        value: req.value,
    }))
}

async fn kv_delete(
    State(state): State<AppState>,
    Path((project, key)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    let origin = realtime::client_origin(&headers);
    if kv_remove(&state, &project, &key, origin.as_deref())? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(err(StatusCode::NOT_FOUND, "key not found"))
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
    Query(paging): Query<ListPaging>,
) -> Result<Json<CollectionListResponse>, (StatusCode, Json<ApiError>)> {
    check_collection(&collection)?;
    let (limit, offset) = paging.sql()?;
    let documents = state.with_db(&project, |conn| {
        let mut stmt = conn
            .prepare_cached(
                "SELECT doc FROM documents WHERE collection = ?1 \
                 ORDER BY updated_at, id LIMIT ?2 OFFSET ?3",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(rusqlite::params![collection, limit, offset], |row| {
                row.get::<_, String>(0)
            })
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
        conn.prepare_cached(
            "SELECT doc FROM documents WHERE collection = ?1 AND id = ?2",
        )
        .map_err(|e| e.to_string())?
        .query_row(rusqlite::params![collection, id], |row| {
            row.get::<_, String>(0)
        })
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
    upsert_doc_origin(state, project, collection, id, document, None)
}

/// Upsert + realtime event (created vs updated distinguished).
/// Every document writer goes through here.
pub(crate) fn upsert_doc_origin(
    state: &AppState,
    project: &str,
    collection: &str,
    id: &str,
    document: &serde_json::Value,
    origin: Option<&str>,
) -> Result<(), (StatusCode, Json<ApiError>)> {
    let raw = document.to_string();
    let created = state.with_db_write(project, |conn| {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM documents WHERE collection = ?1 AND id = ?2)",
                rusqlite::params![collection, id],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        let rowid: i64 = conn
            .prepare_cached(
                "INSERT INTO documents (collection, id, doc) VALUES (?1, ?2, ?3)
                 ON CONFLICT(collection, id) DO UPDATE SET doc = ?3, updated_at = unixepoch()
                 RETURNING rowid",
            )
            .map_err(|e| e.to_string())?
            .query_row(rusqlite::params![collection, id, raw], |row| row.get(0))
            .map_err(|e| e.to_string())?;
        query::index_upsert(conn, rowid, collection, id, document)?;
        Ok(!exists)
    })?;
    realtime::publish_doc(
        state,
        project,
        collection,
        id,
        Some(document),
        created,
        origin,
    );
    Ok(())
}

pub(crate) fn remove_doc(
    state: &AppState,
    project: &str,
    collection: &str,
    id: &str,
    origin: Option<&str>,
) -> Result<bool, (StatusCode, Json<ApiError>)> {
    let deleted = state.with_db_write(project, |conn| {
        let rowid: Option<i64> = conn
            .query_row(
                "SELECT rowid FROM documents WHERE collection = ?1 AND id = ?2",
                rusqlite::params![collection, id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let deleted = conn
            .execute(
                "DELETE FROM documents WHERE collection = ?1 AND id = ?2",
                rusqlite::params![collection, id],
            )
            .map_err(|e| e.to_string())?;
        if let Some(rowid) = rowid {
            query::index_remove(conn, rowid)?;
        }
        Ok(deleted)
    })?;
    if deleted > 0 {
        realtime::publish_doc(state, project, collection, id, None, false, origin);
    }
    Ok(deleted > 0)
}

async fn doc_put(
    State(state): State<AppState>,
    Path((project, collection, id)): Path<(String, String, String)>,
    headers: HeaderMap,
    Json(document): Json<serde_json::Value>,
) -> Result<Json<DocumentResponse>, (StatusCode, Json<ApiError>)> {
    check_collection(&collection)?;
    let origin = realtime::client_origin(&headers);
    upsert_doc_origin(
        &state,
        &project,
        &collection,
        &id,
        &document,
        origin.as_deref(),
    )?;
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
    headers: HeaderMap,
    Json(document): Json<serde_json::Value>,
) -> Result<(StatusCode, Json<DocumentResponse>), (StatusCode, Json<ApiError>)> {
    check_collection(&collection)?;
    let id = document
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("doc-{}", unix_millis()));
    if id == "query" || id == "search" {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "document id is reserved (query/search)",
        ));
    }
    let origin = realtime::client_origin(&headers);
    upsert_doc_origin(
        &state,
        &project,
        &collection,
        &id,
        &document,
        origin.as_deref(),
    )?;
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
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    check_collection(&collection)?;
    let origin = realtime::client_origin(&headers);
    if remove_doc(&state, &project, &collection, &id, origin.as_deref())? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(err(StatusCode::NOT_FOUND, "document not found"))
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
    // Base64 decode of a multi-MB payload is CPU work; keep it
    // off the async workers so one upload cannot stall others.
    let b64_owned = b64.to_string();
    let bytes = tokio::task::spawn_blocking(move || decode_base64(&b64_owned))
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "invalid base64 data"))?;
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
    let size = bytes.len() as u64;
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    tokio::fs::write(dir.join(&id), &bytes)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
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
    if !valid_project_id(&project) || !valid_file_id(&id) {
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
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| err(StatusCode::NOT_FOUND, "file content missing"))?;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .body(Body::from(bytes))
        .expect("response"))
}

/// Delete a project file (metadata row + bytes). Gated by the same
/// `files` permission as upload/download via data_auth; apps use
/// it to clean up attachments (night slice 17, notes images).
async fn file_delete(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(&project) || !valid_file_id(&id) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid file id"));
    }
    let removed = state.with_db(&project, |conn| {
        conn.execute("DELETE FROM files WHERE id = ?1", [&id])
            .map_err(|e| e.to_string())
    })?;
    if removed == 0 {
        return Err(err(StatusCode::NOT_FOUND, "file not found"));
    }
    let path = state
        .data_dir
        .join("projects")
        .join(format!("{project}-files"))
        .join(&id);
    // Bytes may already be gone (manual cleanup); the metadata row
    // is the source of truth, so a missing file is not an error.
    let _ = std::fs::remove_file(&path);
    Ok(StatusCode::NO_CONTENT)
}

/// Orphan attachment scan (night slice 22): project files whose
/// id appears in no document and no KV value. Attachment values
/// in app data carry the file URL (`/api/projects/{p}/files/{id}`)
/// or the bare id, so a substring check over the stored JSON is
/// the reference test. Read-only; cleanup re-scans server-side
/// and only deletes ids that are still orphaned, so a file that
/// became referenced between scan and confirm is never deleted.
fn orphan_files(
    state: &AppState,
    project: &str,
) -> Result<Vec<(String, String, i64, i64)>, (StatusCode, Json<ApiError>)> {
    state.with_db(project, |conn| {
        let mut stmt = conn
            .prepare("SELECT id, name, size, created_at FROM files ORDER BY created_at, id")
            .map_err(|e| e.to_string())?;
        let files = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        let mut haystack = String::new();
        for table in ["documents", "kv"] {
            let col = if table == "documents" { "doc" } else { "value" };
            let mut stmt = conn
                .prepare(&format!("SELECT {col} FROM {table}"))
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            for row in rows {
                haystack.push_str(&row.map_err(|e| e.to_string())?);
                haystack.push('\n');
            }
        }
        Ok(files
            .into_iter()
            .filter(|(id, _, _, _)| !haystack.contains(id.as_str()))
            .collect())
    })
}

async fn file_orphan_scan(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(&project) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
    }
    let orphans = orphan_files(&state, &project)?;
    let total: i64 = orphans.iter().map(|o| o.2).sum();
    Ok(Json(serde_json::json!({
        "orphans": orphans.iter().map(|(id, name, size, created)| serde_json::json!({
            "id": id,
            "filename": name,
            "size": size,
            "updatedAt": created,
        })).collect::<Vec<_>>(),
        "totalBytes": total,
    })))
}

async fn file_orphan_cleanup(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(&project) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
    }
    let wanted: std::collections::HashSet<String> = req
        .get("ids")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if wanted.is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "ids 必填（扫描结果中的文件 id）",
        ));
    }
    // Re-scan: only ids still orphaned right now are deleted.
    let orphans = orphan_files(&state, &project)?;
    let targets: Vec<(String, i64)> = orphans
        .into_iter()
        .filter(|(id, _, _, _)| wanted.contains(id))
        .map(|(id, _, size, _)| (id, size))
        .collect();
    let freed: i64 = targets.iter().map(|t| t.1).sum();
    let ids: Vec<String> = targets.iter().map(|t| t.0.clone()).collect();
    state.with_db(&project, |conn| {
        for id in &ids {
            conn.execute("DELETE FROM files WHERE id = ?1", [id])
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    })?;
    let dir = state
        .data_dir
        .join("projects")
        .join(format!("{project}-files"));
    for id in &ids {
        if valid_file_id(id) {
            let _ = std::fs::remove_file(dir.join(id));
        }
    }
    logs::emit(
        &state,
        "warn",
        "files",
        Some(&project),
        format!("孤儿附件清理：删除 {} 个文件", ids.len()),
        serde_json::json!({ "ids": ids, "freedBytes": freed }),
    );
    Ok(Json(serde_json::json!({
        "deleted": ids.len(),
        "freedBytes": freed,
        "ids": ids,
    })))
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
    if state.auth.single_domain {
        return match serve_app_file(&state, &app, &format!("/{rest}")) {
            Ok(resp) => resp,
            Err(e) => e.into_response(),
        };
    }
    redirect_to_app_origin(&app, &rest, &headers)
}

async fn app_root(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(app): Path<String>,
) -> Response {
    if state.auth.single_domain {
        return match serve_app_file(&state, &app, "/") {
            Ok(resp) => resp,
            Err(e) => e.into_response(),
        };
    }
    redirect_to_app_origin(&app, "", &headers)
}

/// Legacy preview mount: bounce to the draft's own origin.
async fn preview_redirect(headers: HeaderMap, Path(draft_id): Path<String>) -> Response {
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
    // Normalize before any check: `./functions/x`, `functions//x`
    // and (on Windows) `functions\x` must not slip past the
    // manifest/functions guard below. Dot segments are dropped
    // here and the canonicalize+prefix check further down is the
    // hard boundary.
    if rest.split(['/', '\\']).any(|seg| seg == "..") {
        return Err(err(StatusCode::NOT_FOUND, "not found"));
    }
    let rel_owned = rest
        .trim_start_matches('/')
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect::<Vec<_>>()
        .join("/");
    let rel = rel_owned.as_str();
    // Never serve the manifest or backend function sources, even
    // for static apps whose web root is the app directory.
    // Case-insensitive: Windows/macOS filesystems fold case.
    let rel_lower = rel.to_ascii_lowercase();
    if rel_lower == "manifest.json"
        || rel_lower == "functions"
        || rel_lower.starts_with("functions/")
    {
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
                "<script>window.__JM_APP__={{appId:{:?},project:{:?},token:{:?},permissions:{:?},requireAuth:{}}};</script>",
                m.id,
                m.id,
                token,
                perms,
                auth::require_auth(state, &m.id)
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
    single_domain: bool,
    public_url: Option<String>,
    cors_origins: Vec<String>,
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
        single_domain: std::env::var("JM_SINGLE_DOMAIN")
            .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
            .unwrap_or(false),
        public_url: std::env::var("JM_PUBLIC_URL")
            .ok()
            .map(|v| v.trim().trim_end_matches('/').to_string())
            .filter(|v| v.starts_with("http://") || v.starts_with("https://")),
        cors_origins: std::env::var("JM_CORS_ORIGINS")
            .map(|v| {
                v.split(',')
                    .map(|o| o.trim().trim_end_matches('/').to_string())
                    .filter(|o| o.starts_with("http://") || o.starts_with("https://"))
                    .collect()
            })
            .unwrap_or_default(),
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
            "--cors-origins" => {
                let v = args.next().expect("--cors-origins needs a value");
                cfg.cors_origins = v
                    .split(',')
                    .map(|o| o.trim().trim_end_matches('/').to_string())
                    .filter(|o| o.starts_with("http://") || o.starts_with("https://"))
                    .collect();
            }
            "--single-domain" => cfg.single_domain = true,
            "--public-url" => {
                let v = args.next().expect("--public-url needs a value");
                cfg.public_url = Some(v.trim().trim_end_matches('/').to_string());
            }
            "--help" | "-h" => {
                println!(
                    "jm-daemon [--addr host:port] [--data-dir path] [--apps-dir path] \
                     [--allowed-hosts a,b] [--cors-origins a,b] [--no-auth]"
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

fn main() {
    // Handlers do synchronous SQLite/QuickJS work; the default
    // worker count (= cores) lets a few slow queries stall every
    // other request. 16 workers keep light requests flowing
    // while heavy ones block their own thread (slice 26).
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(16)
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(run());
}

async fn run() {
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
        db_gate: Arc::new(std::sync::RwLock::new(())),
        auth: Arc::new(AuthConfig {
            enabled: cfg.auth_enabled,
            master_token,
            allowed_hosts: cfg.allowed_hosts.clone(),
            single_domain: cfg.single_domain,
            public_url: cfg.public_url.clone(),
            cors_origins: cfg.cors_origins.clone(),
            rate_limits: security::RateLimits::from_env(),
        }),
        registry: Arc::new(Mutex::new(None)),
        fn_cache: Arc::new(Mutex::new(HashMap::new())),
        system_db: Arc::new(Mutex::new(tasks::init_system_db(&cfg.data_dir))),
        running_jobs: Arc::new(Mutex::new(std::collections::HashSet::new())),
        logs: logs::init(&cfg.data_dir),
        realtime: realtime::RealtimeHub::new(),
        rate_limiter: Arc::new(security::RateLimiter::new()),
    };
    logs::emit(
        &state,
        "info",
        "system",
        None,
        format!(
            "jm-daemon {} starting on {}",
            env!("CARGO_PKG_VERSION"),
            cfg.addr
        ),
        serde_json::json!({ "auth_enabled": cfg.auth_enabled, "single_domain": cfg.single_domain }),
    );
    // Task engine: recover from downtime/crash (missed runs are
    // skipped, never replayed), sync manifest schedules, then run
    // the 1s scheduler loop alongside the HTTP server.
    tasks::recover(&state);
    tasks::sync_manifest_jobs(&state);
    tokio::spawn(tasks::scheduler_loop(state.clone()));
    tokio::spawn(backup::scheduler_loop(state.clone()));
    tokio::spawn(webdav::scheduler_loop(state.clone()));
    // Webhook deliveries interrupted by a restart resume retrying.
    messaging::resume_pending(&state);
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
        // Field query + FTS search (query.rs). The static
        // segments shadow {id}: document ids "query"/"search"
        // are reserved on the data API (405 for GET/PUT/DELETE,
        // rejected in doc_create).
        .route(
            "/api/projects/{project}/collections/{collection}/query",
            post(query::docs_query),
        )
        .route(
            "/api/projects/{project}/collections/{collection}/search",
            post(query::docs_search),
        )
        .route(
            "/api/projects/{project}/files",
            post(file_upload).layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route(
            "/api/projects/{project}/files/{id}",
            get(file_get).delete(file_delete),
        )
        .route(
            "/api/projects/{project}/files/orphan-scan",
            post(file_orphan_scan),
        )
        .route(
            "/api/projects/{project}/files/orphan-cleanup",
            post(file_orphan_cleanup),
        )
        .route(
            "/api/projects/{project}/jobs",
            get(tasks::jobs_list).post(tasks::jobs_create),
        )
        .route(
            "/api/projects/{project}/jobs/preview",
            post(tasks::jobs_preview),
        )
        .route(
            "/api/projects/{project}/jobs/{id}",
            get(tasks::jobs_get)
                .put(tasks::jobs_update)
                .patch(tasks::jobs_update)
                .delete(tasks::jobs_delete),
        )
        .route(
            "/api/projects/{project}/jobs/{id}/run",
            post(tasks::jobs_run),
        )
        .route(
            "/api/projects/{project}/jobs/{id}/runs",
            get(tasks::jobs_runs),
        )
        .route(
            "/api/projects/{project}/backups",
            get(backup::list).post(backup::create),
        )
        .route(
            "/api/projects/{project}/backups/import",
            post(backup::import).layer(axum::extract::DefaultBodyLimit::max(
                backup::MAX_PACKAGE_BYTES,
            )),
        )
        .route(
            "/api/projects/{project}/backups/schedule",
            get(backup::schedule_get).put(backup::schedule_put),
        )
        .route(
            "/api/projects/{project}/backups/{id}",
            axum::routing::delete(backup::delete_one),
        )
        .route(
            "/api/projects/{project}/backups/{id}/restore",
            post(backup::restore),
        )
        .route(
            "/api/projects/{project}/backups/{id}/download",
            get(backup::download),
        )
        .route(
            "/api/projects/{project}/backups/webdav",
            get(webdav::status).put(webdav::save),
        )
        .route(
            "/api/projects/{project}/backups/webdav/test",
            post(webdav::test),
        )
        .route(
            "/api/projects/{project}/backups/webdav/sync",
            post(webdav::sync),
        )
        .route(
            "/api/projects/{project}/backups/webdav/remote",
            get(webdav::remote_list),
        )
        .route(
            "/api/projects/{project}/backups/webdav/pull",
            post(webdav::pull),
        )
        .route(
            "/api/projects/{project}/webhooks",
            get(messaging::list).post(messaging::create),
        )
        .route(
            "/api/projects/{project}/webhooks/deliveries",
            get(messaging::deliveries),
        )
        .route(
            "/api/projects/{project}/webhooks/trigger",
            post(messaging::trigger),
        )
        .route(
            "/api/projects/{project}/webhooks/{id}",
            axum::routing::delete(messaging::delete_one),
        )
        .route(
            "/api/projects/{project}/webhooks/{id}/test",
            post(messaging::test_one),
        )
        .route(
            "/api/projects/{project}/mail/send",
            post(messaging::mail_send),
        )
        .route(
            "/api/projects/{project}/mail/status",
            get(messaging::mail_status),
        )
        .route(
            "/api/projects/{project}/mail/logs",
            get(messaging::mail_logs),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            data_auth,
        ));
    // Realtime SSE does its own auth (permission-filtered events,
    // ?token= for EventSource), so it is not behind data_auth.
    let realtime_routes =
        Router::new().route("/api/projects/{project}/realtime", get(realtime::subscribe));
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
        .route("/api/ai/chat/stream", post(ai::ai_chat_stream))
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
        .route("/api/store/catalog", get(store::catalog))
        .route("/api/store/install", post(store::install))
        .route("/api/apps/{app_id}/approve", post(install::approve_app))
        .route("/api/apps/{app_id}/uninstall", post(install::uninstall_app))
        .route("/api/ai/config", get(ai_config_get).post(ai_config_post))
        .route("/api/playground/token", post(playground_token))
        .route("/api/jobs", get(tasks::jobs_all))
        .route("/api/logs", get(logs::query_logs))
        .route(
            "/api/backups/{project}",
            get(backup::list).post(backup::create),
        )
        .route(
            "/api/backups/{project}/import",
            post(backup::import).layer(axum::extract::DefaultBodyLimit::max(
                backup::MAX_PACKAGE_BYTES,
            )),
        )
        .route(
            "/api/backups/{project}/schedule",
            get(backup::schedule_get).put(backup::schedule_put),
        )
        .route(
            "/api/backups/{project}/{id}",
            axum::routing::delete(backup::delete_one),
        )
        .route("/api/backups/{project}/{id}/restore", post(backup::restore))
        .route(
            "/api/backups/{project}/{id}/download",
            get(backup::download),
        )
        .route(
            "/api/projects/{project}/api-keys",
            get(apikeys::list_keys).post(apikeys::create_key),
        )
        .route(
            "/api/projects/{project}/api-keys/{id}",
            axum::routing::delete(apikeys::revoke_key),
        )
        .route("/api/mcp/call", post(mcp::mcp_call))
        .route("/api/mcp/status", get(mcp::mcp_status))
        .route("/api/mcp/config", post(mcp::mcp_config))
        .route(
            "/api/mcp/pending/{id}/{decision}",
            post(mcp::mcp_pending_decision),
        )
        .route("/api/forks", get(forks::list).post(forks::create))
        .route("/api/forks/agent-write", post(forks::agent_write))
        .route("/api/forks/{id}", get(forks::detail))
        .route("/api/forks/{id}/write", post(forks::write))
        .route("/api/forks/{id}/merge", post(forks::merge))
        .route("/api/forks/{id}/reject", post(forks::reject))
        .route("/api/forks/{id}/undo", post(forks::undo))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            appgen::master_auth,
        ));
    let auth_api = Router::new()
        .route(
            "/api/projects/{project}/auth/config",
            get(auth::auth_config),
        )
        .route(
            "/api/projects/{project}/auth/register",
            post(auth::register),
        )
        .route("/api/projects/{project}/auth/login", post(auth::login))
        .route("/api/projects/{project}/auth/logout", post(auth::logout))
        .route("/api/projects/{project}/auth/me", get(auth::me))
        .route(
            "/api/projects/{project}/auth/password",
            post(auth::change_password),
        )
        .route(
            "/api/projects/{project}/auth/verify",
            post(auth::verify_email),
        )
        .route(
            "/api/projects/{project}/auth/resend-verification",
            post(auth::resend_verification),
        )
        .route(
            "/api/projects/{project}/auth/password-reset/request",
            post(auth::password_reset_request),
        )
        .route(
            "/api/projects/{project}/auth/password-reset/confirm",
            post(auth::password_reset_confirm),
        )
        .route(
            "/api/projects/{project}/auth/oauth/{provider}/start",
            get(oauth::start),
        )
        .route(
            "/api/projects/{project}/auth/oauth/{provider}/callback",
            get(oauth::callback),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::auth_api_guard,
        ));
    let console_api = Router::new()
        .route("/api/console/session", get(console::session))
        .route("/api/console/overview", get(console::overview))
        .route("/api/console/projects", get(console::projects))
        .route(
            "/api/console/projects/{project}/kv",
            get(console::kv_entries),
        )
        .route(
            "/api/console/projects/{project}/kv/{key}",
            axum::routing::put(console::kv_put).delete(console::kv_delete),
        )
        .route(
            "/api/console/projects/{project}/collections",
            get(console::collections),
        )
        .route(
            "/api/console/projects/{project}/collections/{collection}",
            get(console::documents),
        )
        .route(
            "/api/console/projects/{project}/collections/{collection}/{id}",
            axum::routing::put(console::document_put).delete(console::document_delete),
        )
        .route("/api/console/projects/{project}/files", get(console::files))
        .route(
            "/api/console/projects/{project}/files/{id}/download",
            get(console::file_download),
        )
        .route(
            "/api/console/projects/{project}/files/{id}",
            axum::routing::delete(console::file_delete),
        )
        .route("/api/console/apps", get(console::apps))
        .route(
            "/api/console/apps/{app_id}/approve",
            post(console::app_approve),
        )
        .route(
            "/api/console/apps/{app_id}/uninstall",
            post(console::app_uninstall),
        )
        .route("/api/console/forks", get(forks::list))
        .route("/api/console/forks/{id}", get(forks::detail))
        .route("/api/console/forks/{id}/merge", post(forks::merge))
        .route("/api/console/forks/{id}/reject", post(forks::reject))
        .route("/api/console/forks/{id}/undo", post(forks::undo))
        .route("/api/console/jobs", get(console::jobs))
        .route("/api/console/jobs/preview", post(tasks::jobs_preview))
        .route("/api/console/jobs/{project}", post(console::job_create))
        .route(
            "/api/console/jobs/{project}/{id}",
            axum::routing::put(console::job_update).delete(console::job_delete),
        )
        .route("/api/console/logs", get(logs::query_logs))
        .route(
            "/api/console/backups/{project}",
            get(backup::list).post(backup::create),
        )
        .route(
            "/api/console/backups/{project}/import",
            post(backup::import).layer(axum::extract::DefaultBodyLimit::max(
                backup::MAX_PACKAGE_BYTES,
            )),
        )
        .route(
            "/api/console/backups/{project}/schedule",
            get(backup::schedule_get).put(backup::schedule_put),
        )
        .route(
            "/api/console/backups/{project}/{id}",
            axum::routing::delete(backup::delete_one),
        )
        .route(
            "/api/console/backups/{project}/{id}/restore",
            post(backup::restore),
        )
        .route(
            "/api/console/backups/{project}/{id}/download",
            get(backup::download),
        )
        .route(
            "/api/console/jobs/{project}/{id}/run",
            post(console::job_run),
        )
        .route(
            "/api/console/jobs/{project}/{id}/runs",
            get(console::job_runs),
        )
        .route("/api/console/mcp/status", get(console::mcp_status))
        .route("/api/console/mcp/config", post(console::mcp_config))
        .route(
            "/api/console/mcp/pending/{id}/{decision}",
            post(console::mcp_decision),
        )
        .route(
            "/api/console/ai/config",
            get(console::ai_config).post(console::ai_config_save),
        )
        .route("/api/console/ai/test", post(console::ai_test))
        .route("/api/console/ai/usage", get(ai::usage_summary))
        .route(
            "/api/console/projects/{project}/users",
            get(auth::console_users).post(auth::console_create_user),
        )
        .route(
            "/api/console/projects/{project}/users/{id}",
            axum::routing::patch(auth::console_update_user),
        )
        .route(
            "/api/console/projects/{project}/users/{id}/password",
            post(auth::console_reset_password),
        )
        .route(
            "/api/console/projects/{project}/auth-settings",
            axum::routing::put(auth::console_auth_settings),
        )
        .route(
            "/api/console/projects/{project}/invites",
            get(auth::console_invites).post(auth::console_create_invite),
        )
        .route(
            "/api/console/projects/{project}/invites/{id}",
            axum::routing::delete(auth::console_revoke_invite),
        )
        .route(
            "/api/console/projects/{project}/oauth-providers",
            get(oauth::console_list),
        )
        .route(
            "/api/console/projects/{project}/oauth-providers/{provider}",
            axum::routing::put(oauth::console_save).delete(oauth::console_delete),
        )
        .route(
            "/api/console/projects/{project}/api-keys",
            get(apikeys::list_keys).post(apikeys::create_key),
        )
        .route(
            "/api/console/projects/{project}/api-keys/{id}",
            axum::routing::delete(apikeys::revoke_key),
        )
        .route(
            "/api/console/projects/{project}/webhooks",
            get(messaging::console_list).post(messaging::console_create),
        )
        .route(
            "/api/console/projects/{project}/webhooks/deliveries",
            get(messaging::console_deliveries),
        )
        .route(
            "/api/console/projects/{project}/webhooks/trigger",
            post(messaging::console_trigger),
        )
        .route(
            "/api/console/projects/{project}/webhooks/{id}",
            axum::routing::delete(messaging::console_delete),
        )
        .route(
            "/api/console/projects/{project}/webhooks/{id}/test",
            post(messaging::console_test),
        )
        .route(
            "/api/console/mail/config",
            get(messaging::console_smtp_config_get).post(messaging::console_smtp_config_save),
        )
        .route("/api/console/mail/test", post(messaging::console_mail_test))
        .route(
            "/api/console/projects/{project}/mail/logs",
            get(messaging::console_mail_logs),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            console::console_auth,
        ));
    let app = Router::new()
        .route("/health", get(health))
        .route("/console", get(console::console_page))
        .route("/console/login", post(console::login))
        .route("/auth/verify", get(auth::verify_page))
        .route("/auth/reset", get(auth::reset_page))
        .route("/console/logout", post(console::logout))
        .merge(console_api)
        .route("/api/apps", get(app_registry))
        .merge(appgen_routes)
        .route("/apps-preview/{draft_id}", get(preview_redirect))
        .route("/apps-preview/{draft_id}/", get(preview_redirect))
        .merge(data)
        .merge(realtime_routes)
        .merge(auth_api)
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
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            security::security_layer,
        ))
        // Global request-body cap (route layers raise it where a
        // bigger payload is legitimate: file upload 32 MiB,
        // backup import 512 MiB). Everything else — JSON APIs,
        // auth, console, MCP — is capped at 4 MiB.
        .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            logs::request_log,
        ))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(&cfg.addr)
        .await
        .unwrap_or_else(|e| panic!("bind {}: {e}", cfg.addr));
    println!(
        "jm-daemon {} listening on http://{} (data dir: {}, apps dir: {}, auth: {}, ai: {}, console: /console, app origins: {})",
        env!("CARGO_PKG_VERSION"),
        cfg.addr,
        cfg.data_dir.display(),
        cfg.apps_dir.display(),
        if cfg.auth_enabled {
            "on"
        } else {
            "OFF (--no-auth)"
        },
        ai_state,
        if cfg.single_domain {
            "single-domain /apps/<id>/"
        } else {
            "per-app subdomain"
        }
    );
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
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
            origin: String::new(),
            require_auth: false,
            ai_profiles: Vec::new(),
            public_functions: Vec::new(),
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
