//! jm-daemon: the jmspace BaaS backend.
//!
//! Runs standalone (`cargo run -p jm-daemon`) with no browser/shell
//! involved, so the same binary serves the local desktop base and a
//! server deployment. Apps talk to it over HTTP via the JS SDK;
//! the shell only spawns/connects to it, never links its internals.
//!
//! Config (flags override env):
//!   --addr <host:port>   JM_DAEMON_ADDR   default 127.0.0.1:8787
//!   --data-dir <path>    JM_DATA_DIR      default ./jm-data
//!   --apps-dir <path>    JM_APPS_DIR      default ./apps
//!   --allowed-hosts <a,b> JM_ALLOWED_HOSTS extra Host values to accept
//!   --no-auth                             DISABLE auth (dev escape hatch)
//!
//! Capabilities: per-project KV, document collections, file storage,
//! static app hosting (`/apps/<app_id>/` serves
//! `<apps-dir>/<app_id>/dist/` with SPA fallback), and the app
//! registry (`GET /api/apps`, scanned from `<apps-dir>/*/manifest.json`).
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
    ApiError, AppInfo, AppManifest, AppRegistryResponse, CollectionListResponse,
    DocumentResponse, FileResponse, FileUploadRequest, HealthResponse, KvEntry, KvListResponse,
    KvPutRequest, PROTOCOL_VERSION, normalize_permission, permission_granted, valid_project_id,
};
use rusqlite::{Connection, OptionalExtension};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
struct AppState {
    data_dir: PathBuf,
    apps_dir: PathBuf,
    /// Open per-project connections, created on first use.
    dbs: Arc<Mutex<HashMap<String, Connection>>>,
    auth: Arc<AuthConfig>,
    /// Registry cache: (scanned_at, apps). Manifests change rarely;
    /// a 1s TTL keeps auth checks off the filesystem hot path.
    registry: Arc<Mutex<Option<(std::time::Instant, Vec<AppManifest>)>>>,
}

struct AuthConfig {
    enabled: bool,
    master_token: String,
    allowed_hosts: Vec<String>,
}

impl AppState {
    fn with_db<T>(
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
            std::fs::create_dir_all(&dir).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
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

fn err(status: StatusCode, msg: &str) -> (StatusCode, Json<ApiError>) {
    (status, Json(ApiError { error: msg.to_string() }))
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

fn random_hex(bytes: usize) -> String {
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
fn scan_manifests(apps_dir: &std::path::Path) -> Vec<AppManifest> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(apps_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let manifest_path = entry.path().join("manifest.json");
        let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        if let Ok(m) = serde_json::from_str::<AppManifest>(&raw) {
            if valid_project_id(&m.id) {
                out.push(m);
            }
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

impl AppState {
    fn manifests(&self) -> Vec<AppManifest> {
        let mut cache = self.registry.lock().expect("registry mutex");
        if let Some((at, apps)) = cache.as_ref() {
            if at.elapsed() < std::time::Duration::from_secs(1) {
                return apps.clone();
            }
        }
        let apps = scan_manifests(&self.apps_dir);
        *cache = Some((std::time::Instant::now(), apps.clone()));
        apps
    }
}

async fn app_registry(State(state): State<AppState>) -> Json<AppRegistryResponse> {
    let apps = state
        .manifests()
        .into_iter()
        .map(|m| {
            let built = state
                .apps_dir
                .join(&m.id)
                .join("dist")
                .join("index.html")
                .is_file();
            AppInfo {
                entry_url: format!("/apps/{}/", m.id),
                built,
                id: m.id,
                name: m.name,
                version: m.version,
                description: m.description,
                entry: m.entry,
                permissions: m
                    .permissions
                    .iter()
                    .map(|p| normalize_permission(p))
                    .collect(),
                icon: m.icon,
                color: m.color,
            }
        })
        .collect();
    Json(AppRegistryResponse { apps })
}

/// Host validation against DNS rebinding: only loopback names or
/// explicitly allowed hosts may talk to the daemon.
fn host_allowed(headers: &HeaderMap, allowed: &[String]) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let name = host
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(host)
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    matches!(name.as_str(), "127.0.0.1" | "localhost" | "::1")
        || allowed.iter().any(|a| a.eq_ignore_ascii_case(&name))
}

async fn host_guard(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if host_allowed(req.headers(), &state.auth.allowed_hosts) {
        next.run(req).await
    } else {
        err(StatusCode::FORBIDDEN, "host not allowed").into_response()
    }
}

fn request_token(req: &Request) -> Option<String> {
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
        q.split('&').find_map(|pair| {
            pair.strip_prefix("token=").map(|t| t.to_string())
        })
    })
}

/// Auth + permission re-check for the data API. Path shape:
/// /api/projects/{project}/(kv|collections|files)/...
async fn data_auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if !state.auth.enabled {
        return next.run(req).await;
    }
    let segments: Vec<&str> = req.uri().path().split('/').filter(|s| !s.is_empty()).collect();
    let (project, required) = match segments.as_slice() {
        ["api", "projects", project, kind, ..] => {
            let required = match *kind {
                "kv" => "data.kv",
                "collections" => "data.collections",
                "files" => "files",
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
    // manifest must declare the required permission.
    let manifests = state.manifests();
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

fn upsert_doc(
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

fn unix_millis() -> u128 {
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
    let bytes = decode_base64(b64)
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "invalid base64 data"))?;
    let mime = mime_for(&req.name, &mime_hint);
    let safe_name: String = req
        .name
        .chars()
        .map(|c| if c.is_alphanumeric() || "._-".contains(c) { c } else { '_' })
        .collect();
    let id = format!("{}-{}", unix_millis(), safe_name);
    let dir = state.data_dir.join("projects").join(format!("{project}-files"));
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
        conn.query_row(
            "SELECT name, mime FROM files WHERE id = ?1",
            [&id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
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
    let bytes = std::fs::read(&path)
        .map_err(|_| err(StatusCode::NOT_FOUND, "file content missing"))?;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .body(Body::from(bytes))
        .expect("response"))
}

// ---------------------------------------------------------------------------
// Static app hosting: /apps/<app_id>/... -> <apps-dir>/<app_id>/dist/...
// ---------------------------------------------------------------------------

async fn app_static(
    State(state): State<AppState>,
    Path((app, rest)): Path<(String, String)>,
) -> Result<Response, (StatusCode, Json<ApiError>)> {
    serve_app_file(&state, &app, &rest)
}

async fn app_root(
    State(state): State<AppState>,
    Path(app): Path<String>,
) -> Result<Response, (StatusCode, Json<ApiError>)> {
    serve_app_file(&state, &app, "")
}

fn serve_app_file(
    state: &AppState,
    app: &str,
    rest: &str,
) -> Result<Response, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(app) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid app id"));
    }
    let dist = state.apps_dir.join(app).join("dist");
    let dist_canon = dist
        .canonicalize()
        .map_err(|_| err(StatusCode::NOT_FOUND, "app not built (missing dist/)"))?;
    let rel = rest.trim_start_matches('/');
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
    let mut bytes = std::fs::read(&file)
        .map_err(|_| err(StatusCode::NOT_FOUND, "not found"))?;
    // Inject the app's capability token into its entry page so the
    // frontend can call the data API. Only index.html gets it; the
    // token is bound to this app id + manifest permissions.
    if state.auth.enabled
        && file.file_name().and_then(|n| n.to_str()) == Some("index.html")
    {
        if let Some(m) = state.manifests().into_iter().find(|m| m.id == app) {
            let token = app_token(&state.auth.master_token, &m);
            let perms: Vec<String> =
                m.permissions.iter().map(|p| normalize_permission(p)).collect();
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
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(bytes))
        .expect("response"))
}


struct Config {
    addr: String,
    data_dir: PathBuf,
    apps_dir: PathBuf,
    allowed_hosts: Vec<String>,
    auth_enabled: bool,
}

fn config() -> Config {
    let mut cfg = Config {
        addr: std::env::var("JM_DAEMON_ADDR").unwrap_or_else(|_| "127.0.0.1:8787".into()),
        data_dir: PathBuf::from(std::env::var("JM_DATA_DIR").unwrap_or_else(|_| "jm-data".into())),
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
    };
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
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            data_auth,
        ));
    let app = Router::new()
        .route("/health", get(health))
        .route("/api/apps", get(app_registry))
        .merge(data)
        .route("/apps/{app}", get(app_root))
        .route("/apps/{app}/", get(app_root))
        .route("/apps/{app}/{*rest}", get(app_static))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            host_guard,
        ))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(&cfg.addr)
        .await
        .unwrap_or_else(|e| panic!("bind {}: {e}", cfg.addr));
    println!(
        "jm-daemon {} listening on http://{} (data dir: {}, apps dir: {}, auth: {})",
        env!("CARGO_PKG_VERSION"),
        cfg.addr,
        cfg.data_dir.display(),
        cfg.apps_dir.display(),
        if cfg.auth_enabled { "on" } else { "OFF (--no-auth)" }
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
        }
    }

    #[test]
    fn app_token_binds_id_and_permissions() {
        let a = app_token("master", &manifest("bitable", &["data.collections", "files"]));
        // Permission order and legacy names do not change the token.
        let b = app_token("master", &manifest("bitable", &["files", "collections"]));
        assert_eq!(a, b);
        // Different app or permission set -> different token.
        assert_ne!(a, app_token("master", &manifest("notes", &["data.collections", "files"])));
        assert_ne!(a, app_token("master", &manifest("bitable", &["data.collections"])));
        assert_ne!(a, app_token("other-master", &manifest("bitable", &["data.collections", "files"])));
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
