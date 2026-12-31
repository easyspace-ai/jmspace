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
//!
//! Data isolation: one SQLite file per project under
//! `<data-dir>/projects/<project>.db`.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use jm_contracts::{
    ApiError, HealthResponse, KvEntry, KvListResponse, KvPutRequest, PROTOCOL_VERSION,
    valid_project_id,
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

fn config() -> (String, PathBuf) {
    let mut addr = std::env::var("JM_DAEMON_ADDR").unwrap_or_else(|_| "127.0.0.1:8787".into());
    let mut data_dir =
        PathBuf::from(std::env::var("JM_DATA_DIR").unwrap_or_else(|_| "jm-data".into()));
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" => addr = args.next().expect("--addr needs a value"),
            "--data-dir" => data_dir = PathBuf::from(args.next().expect("--data-dir needs a value")),
            "--help" | "-h" => {
                println!("jm-daemon [--addr host:port] [--data-dir path]");
                std::process::exit(0);
            }
            other => {
                eprintln!("unknown argument: {other} (try --help)");
                std::process::exit(2);
            }
        }
    }
    (addr, data_dir)
}

#[tokio::main]
async fn main() {
    let (addr, data_dir) = config();
    let state = AppState {
        data_dir: data_dir.clone(),
        dbs: Arc::new(Mutex::new(HashMap::new())),
    };
    let app = Router::new()
        .route("/health", get(health))
        .route("/api/projects/{project}/kv", get(kv_list))
        .route(
            "/api/projects/{project}/kv/{key}",
            get(kv_get).put(kv_put).delete(kv_delete),
        )
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| panic!("bind {addr}: {e}"));
    println!(
        "jm-daemon {} listening on http://{addr} (data dir: {})",
        env!("CARGO_PKG_VERSION"),
        data_dir.display()
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .expect("serve");
}
