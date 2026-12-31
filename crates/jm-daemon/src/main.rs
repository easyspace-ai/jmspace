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
//!
//! Capabilities: per-project KV, document collections, file storage,
//! and static app hosting (`/apps/<app_id>/` serves
//! `<apps-dir>/<app_id>/dist/` with SPA fallback).
//!
//! Data isolation: one SQLite file per project under
//! `<data-dir>/projects/<project>.db`.

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{StatusCode, header},
    response::Response,
    routing::{get, post},
};
use jm_contracts::{
    ApiError, CollectionListResponse, DocumentResponse, FileResponse, FileUploadRequest,
    HealthResponse, KvEntry, KvListResponse, KvPutRequest, PROTOCOL_VERSION, valid_project_id,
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
    let bytes = std::fs::read(&file)
        .map_err(|_| err(StatusCode::NOT_FOUND, "not found"))?;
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


fn config() -> (String, PathBuf, PathBuf) {
    let mut addr = std::env::var("JM_DAEMON_ADDR").unwrap_or_else(|_| "127.0.0.1:8787".into());
    let mut data_dir =
        PathBuf::from(std::env::var("JM_DATA_DIR").unwrap_or_else(|_| "jm-data".into()));
    let mut apps_dir =
        PathBuf::from(std::env::var("JM_APPS_DIR").unwrap_or_else(|_| "apps".into()));
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" => addr = args.next().expect("--addr needs a value"),
            "--data-dir" => data_dir = PathBuf::from(args.next().expect("--data-dir needs a value")),
            "--apps-dir" => apps_dir = PathBuf::from(args.next().expect("--apps-dir needs a value")),
            "--help" | "-h" => {
                println!("jm-daemon [--addr host:port] [--data-dir path] [--apps-dir path]");
                std::process::exit(0);
            }
            other => {
                eprintln!("unknown argument: {other} (try --help)");
                std::process::exit(2);
            }
        }
    }
    (addr, data_dir, apps_dir)
}

#[tokio::main]
async fn main() {
    let (addr, data_dir, apps_dir) = config();
    let state = AppState {
        data_dir: data_dir.clone(),
        apps_dir: apps_dir.clone(),
        dbs: Arc::new(Mutex::new(HashMap::new())),
    };
    let app = Router::new()
        .route("/health", get(health))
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
        .route("/apps/{app}", get(app_root))
        .route("/apps/{app}/", get(app_root))
        .route("/apps/{app}/{*rest}", get(app_static))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| panic!("bind {addr}: {e}"));
    println!(
        "jm-daemon {} listening on http://{addr} (data dir: {}, apps dir: {})",
        env!("CARGO_PKG_VERSION"),
        data_dir.display(),
        apps_dir.display()
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .expect("serve");
}
