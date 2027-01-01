//! Fork / merge / undo for project data (Forkbase-inspired).
//!
//! Model choice: copy-on-write overlay, not a whole-database
//! snapshot. Each project is one SQLite file; copying it per
//! agent run is O(database) and diffing two copies is a full
//! scan. Instead a fork is a change-set in system.db: the first
//! time a fork touches a KV key / document, the current main
//! value is captured as `base_value` (the snapshot of exactly
//! the touched rows), and writes land in `fork_value` only.
//! Reads on the fork overlay fork_value over main. Diff is
//! base vs fork (field-level for JSON objects); merge re-checks
//! main against base per row — if main moved since the fork
//! touched it, that row conflicts and the merge strategy
//! decides (fail / fork wins / main wins). Merge records
//! `pre_merge_value` per applied row, so undo restores each
//! document/key to its pre-merge state (and refuses if main
//! has since moved past the merged value, unless forced).
//!
//! Who writes forks: MCP `write_data` (the pending-approval
//! item and the fork are the same review unit — approving the
//! pending item merges the fork, rejecting discards it; no
//! parallel track) and the shell Agent's save-to-bitable.
//! Direct app/user writes stay direct; forks are for
//! agent-originated writes that a human reviews as a diff.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use jm_contracts::{ApiError, valid_project_id};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

use crate::{AppState, err, random_hex, unix_millis};

fn now_secs() -> i64 {
    (unix_millis() / 1000) as i64
}

fn ensure_tables(state: &AppState) {
    let db = state.system_db.lock().expect("system db");
    let _ = db.execute_batch(
        "CREATE TABLE IF NOT EXISTS forks (
            id TEXT PRIMARY KEY,
            project TEXT NOT NULL,
            source TEXT NOT NULL,
            title TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'open',
            created_at INTEGER NOT NULL,
            decided_at INTEGER
        );
        CREATE TABLE IF NOT EXISTS fork_changes (
            fork_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            collection TEXT NOT NULL DEFAULT '',
            item_id TEXT NOT NULL,
            base_value TEXT,
            fork_value TEXT,
            pre_merge_value TEXT,
            applied INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (fork_id, kind, collection, item_id)
        );",
    );
}

fn audit(state: &AppState, project: &str, action: &str, detail: Value) {
    crate::logs::emit(
        state,
        "info",
        "fork",
        Some(project),
        format!("分叉 {action}"),
        detail,
    );
}

#[derive(Clone)]
pub(crate) struct Fork {
    pub id: String,
    pub project: String,
    pub source: String,
    pub title: String,
    pub status: String,
    pub created_at: i64,
    pub decided_at: Option<i64>,
}

#[derive(Clone)]
struct Change {
    kind: String, // kv | doc
    collection: String,
    item_id: String,
    base: Option<Value>,
    fork: Option<Value>,
    pre_merge: Option<Value>,
    applied: bool,
}

fn parse_opt(raw: Option<String>) -> Option<Value> {
    raw.and_then(|s| serde_json::from_str(&s).ok())
}

pub(crate) fn get_fork(state: &AppState, id: &str) -> Option<Fork> {
    ensure_tables(state);
    let db = state.system_db.lock().expect("system db");
    db.query_row(
        "SELECT id, project, source, title, status, created_at, decided_at
         FROM forks WHERE id = ?1",
        [id],
        |row| {
            Ok(Fork {
                id: row.get(0)?,
                project: row.get(1)?,
                source: row.get(2)?,
                title: row.get(3)?,
                status: row.get(4)?,
                created_at: row.get(5)?,
                decided_at: row.get(6)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

fn list_forks(state: &AppState, project: Option<&str>, status: Option<&str>) -> Vec<Fork> {
    ensure_tables(state);
    let db = state.system_db.lock().expect("system db");
    let Ok(mut stmt) = db.prepare(
        "SELECT id, project, source, title, status, created_at, decided_at
         FROM forks ORDER BY created_at DESC LIMIT 200",
    ) else {
        return Vec::new();
    };
    let rows = stmt.query_map([], |row| {
        Ok(Fork {
            id: row.get(0)?,
            project: row.get(1)?,
            source: row.get(2)?,
            title: row.get(3)?,
            status: row.get(4)?,
            created_at: row.get(5)?,
            decided_at: row.get(6)?,
        })
    });
    match rows {
        Ok(rows) => rows
            .flatten()
            .filter(|f| project.is_none_or(|p| f.project == p))
            .filter(|f| status.is_none_or(|s| f.status == s))
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn changes(state: &AppState, fork_id: &str) -> Vec<Change> {
    ensure_tables(state);
    let db = state.system_db.lock().expect("system db");
    let Ok(mut stmt) = db.prepare(
        "SELECT kind, collection, item_id, base_value, fork_value, pre_merge_value, applied
         FROM fork_changes WHERE fork_id = ?1 ORDER BY kind, collection, item_id",
    ) else {
        return Vec::new();
    };
    let rows = stmt.query_map([fork_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, i64>(6)?,
        ))
    });
    match rows {
        Ok(rows) => rows
            .flatten()
            .map(
                |(kind, collection, item_id, base, fork, pre, applied)| Change {
                    kind,
                    collection,
                    item_id,
                    base: parse_opt(base),
                    fork: parse_opt(fork),
                    pre_merge: parse_opt(pre),
                    applied: applied != 0,
                },
            )
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Current main value of one row (None = absent).
fn main_value(
    state: &AppState,
    project: &str,
    kind: &str,
    collection: &str,
    item_id: &str,
) -> Result<Option<Value>, String> {
    let raw = state
        .with_db(project, |conn| {
            let sql = if kind == "kv" {
                "SELECT value FROM kv WHERE key = ?1"
            } else {
                "SELECT doc FROM documents WHERE collection = ?1 AND id = ?2"
            };
            if kind == "kv" {
                conn.query_row(sql, [item_id], |row| row.get::<_, String>(0))
                    .optional()
                    .map_err(|e| e.to_string())
            } else {
                conn.query_row(sql, rusqlite::params![collection, item_id], |row| {
                    row.get::<_, String>(0)
                })
                .optional()
                .map_err(|e| e.to_string())
            }
        })
        .map_err(|(_, e)| e.0.error)?;
    Ok(parse_opt(raw))
}

pub(crate) fn create_fork(
    state: &AppState,
    project: &str,
    source: &str,
    title: &str,
) -> Result<Fork, String> {
    if !valid_project_id(project) {
        return Err(format!("project id 不合法：{project:?}"));
    }
    ensure_tables(state);
    let fork = Fork {
        id: format!("fork-{}-{}", unix_millis(), random_hex(4)),
        project: project.to_string(),
        source: source.to_string(),
        title: title.to_string(),
        status: "open".to_string(),
        created_at: now_secs(),
        decided_at: None,
    };
    {
        let db = state.system_db.lock().expect("system db");
        db.execute(
            "INSERT INTO forks (id, project, source, title, status, created_at)
             VALUES (?1, ?2, ?3, ?4, 'open', ?5)",
            rusqlite::params![
                fork.id,
                fork.project,
                fork.source,
                fork.title,
                fork.created_at
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    audit(
        state,
        project,
        "created",
        json!({"fork_id": fork.id, "source": source, "title": title}),
    );
    Ok(fork)
}

/// One write op, same shape as MCP write_data:
/// kv_put/kv_delete/doc_put/doc_delete.
pub(crate) fn fork_write(state: &AppState, fork_id: &str, args: &Value) -> Result<Value, String> {
    let fork = get_fork(state, fork_id).ok_or("分叉不存在")?;
    if fork.status != "open" {
        return Err(format!("分叉已{}，不能再写", fork.status));
    }
    let op = args.get("op").and_then(|v| v.as_str()).unwrap_or_default();
    let (kind, collection, item_id, value): (&str, String, String, Option<Value>) = match op {
        "kv_put" => {
            let key = args
                .get("key")
                .and_then(|v| v.as_str())
                .ok_or("kv_put 需要 key")?;
            let value = args.get("value").cloned().ok_or("kv_put 需要 value")?;
            ("kv", String::new(), key.to_string(), Some(value))
        }
        "kv_delete" => {
            let key = args
                .get("key")
                .and_then(|v| v.as_str())
                .ok_or("kv_delete 需要 key")?;
            ("kv", String::new(), key.to_string(), None)
        }
        "doc_put" => {
            let collection = args
                .get("collection")
                .and_then(|v| v.as_str())
                .ok_or("doc_put 需要 collection")?;
            if !valid_project_id(collection) {
                return Err(format!("collection 名不合法：{collection:?}"));
            }
            let doc = args
                .get("document")
                .cloned()
                .ok_or("doc_put 需要 document")?;
            if !doc.is_object() {
                return Err("document 必须是 JSON 对象".into());
            }
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .or_else(|| doc.get("id").and_then(|v| v.as_str()))
                .ok_or("doc_put 需要 id")?;
            ("doc", collection.to_string(), id.to_string(), Some(doc))
        }
        "doc_delete" => {
            let collection = args
                .get("collection")
                .and_then(|v| v.as_str())
                .ok_or("doc_delete 需要 collection")?;
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or("doc_delete 需要 id")?;
            ("doc", collection.to_string(), id.to_string(), None)
        }
        other => return Err(format!("未知 op {other:?}")),
    };
    // Capture base on first touch only: later writes to the same
    // row keep the original snapshot, so diff/conflict semantics
    // stay anchored at fork time.
    let existing = changes(state, fork_id)
        .into_iter()
        .find(|c| c.kind == kind && c.collection == collection && c.item_id == item_id);
    let base = match &existing {
        Some(c) => c.base.clone(),
        None => main_value(state, &fork.project, kind, &collection, &item_id)?,
    };
    {
        let db = state.system_db.lock().expect("system db");
        db.execute(
            "INSERT INTO fork_changes (fork_id, kind, collection, item_id, base_value, fork_value)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(fork_id, kind, collection, item_id)
             DO UPDATE SET fork_value = ?6",
            rusqlite::params![
                fork_id,
                kind,
                collection,
                item_id,
                base.as_ref().map(|v| v.to_string()),
                value.as_ref().map(|v| v.to_string()),
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    audit(
        state,
        &fork.project,
        "write",
        json!({"fork_id": fork_id, "op": op, "collection": collection, "item_id": item_id}),
    );
    Ok(diff_view(state, &fork))
}

/// Overlay read for MCP read_data with fork_id: returns the
/// fork's view of one row if the fork touched it.
pub(crate) fn fork_overlay(
    state: &AppState,
    fork_id: &str,
    kind: &str,
    collection: &str,
    item_id: &str,
) -> Option<Option<Value>> {
    changes(state, fork_id)
        .into_iter()
        .find(|c| c.kind == kind && c.collection == collection && c.item_id == item_id)
        .map(|c| c.fork)
}

fn field_diff(base: &Option<Value>, fork: &Option<Value>) -> Vec<Value> {
    match (base, fork) {
        (Some(Value::Object(b)), Some(Value::Object(f))) => {
            let keys: BTreeSet<&String> = b.keys().chain(f.keys()).collect();
            keys.into_iter()
                .filter(|k| b.get(*k) != f.get(*k))
                .map(|k| {
                    json!({
                        "field": k,
                        "change": if !b.contains_key(k) { "added" }
                                  else if !f.contains_key(k) { "removed" }
                                  else { "modified" },
                        "base": b.get(k),
                        "fork": f.get(k),
                    })
                })
                .collect()
        }
        _ => vec![json!({"field": "(value)", "change": "modified", "base": base, "fork": fork})],
    }
}

fn change_view(state: &AppState, fork: &Fork, c: &Change) -> Value {
    let current =
        main_value(state, &fork.project, &c.kind, &c.collection, &c.item_id).unwrap_or(None);
    let conflict = fork.status == "open" && current != c.base && current != c.fork;
    json!({
        "kind": c.kind,
        "collection": c.collection,
        "item_id": c.item_id,
        "change": if c.base.is_none() { "added" }
                  else if c.fork.is_none() { "deleted" }
                  else { "modified" },
        "base": c.base,
        "fork": c.fork,
        "current_main": current,
        "conflict": conflict,
        "fields": field_diff(&c.base, &c.fork),
        "applied": c.applied,
    })
}

pub(crate) fn diff_view(state: &AppState, fork: &Fork) -> Value {
    let cs = changes(state, &fork.id);
    let views: Vec<Value> = cs.iter().map(|c| change_view(state, fork, c)).collect();
    let conflicts = views
        .iter()
        .filter(|v| v["conflict"] == json!(true))
        .count();
    json!({
        "id": fork.id,
        "project": fork.project,
        "source": fork.source,
        "title": fork.title,
        "status": fork.status,
        "created_at": fork.created_at,
        "decided_at": fork.decided_at,
        "changes": views,
        "change_count": views.len(),
        "conflict_count": conflicts,
    })
}

fn set_status(state: &AppState, fork_id: &str, status: &str) {
    let db = state.system_db.lock().expect("system db");
    let _ = db.execute(
        "UPDATE forks SET status = ?2, decided_at = ?3 WHERE id = ?1",
        rusqlite::params![fork_id, status, now_secs()],
    );
}

fn apply_value(
    state: &AppState,
    project: &str,
    c: &Change,
    value: &Option<Value>,
) -> Result<(), String> {
    let map_err = |e: (StatusCode, Json<ApiError>)| e.1.0.error;
    match (&c.kind[..], value) {
        ("kv", Some(v)) => {
            crate::kv_set(state, project, &c.item_id, v, Some("fork")).map_err(map_err)
        }
        ("kv", None) => crate::kv_remove(state, project, &c.item_id, Some("fork"))
            .map(|_| ())
            .map_err(map_err),
        ("doc", Some(v)) => {
            crate::upsert_doc_origin(state, project, &c.collection, &c.item_id, v, Some("fork"))
                .map_err(map_err)
        }
        ("doc", None) => crate::remove_doc(state, project, &c.collection, &c.item_id, Some("fork"))
            .map(|_| ())
            .map_err(map_err),
        _ => Err("未知变更类型".into()),
    }
}

/// Merge an open fork. strategy: "fail" (default — any conflict
/// aborts, nothing applied), "fork" (fork wins conflicts),
/// "main" (conflicted rows skipped, rest applied).
pub(crate) fn merge_fork(state: &AppState, fork_id: &str, strategy: &str) -> Result<Value, String> {
    let fork = get_fork(state, fork_id).ok_or("分叉不存在")?;
    if fork.status == "merged" {
        return Ok(json!({"id": fork_id, "status": "merged", "already": true}));
    }
    if fork.status != "open" {
        return Err(format!("分叉已{}，不能合并", fork.status));
    }
    if !["fail", "fork", "main"].contains(&strategy) {
        return Err(format!("strategy 只能是 fail/fork/main，收到 {strategy:?}"));
    }
    let cs = changes(state, fork_id);
    let mut plan: Vec<(Change, Option<Value>, bool)> = Vec::new(); // change, current, conflict
    for c in &cs {
        let current = main_value(state, &fork.project, &c.kind, &c.collection, &c.item_id)?;
        let conflict = current != c.base && current != c.fork;
        plan.push((c.clone(), current, conflict));
    }
    let conflicted: Vec<String> = plan
        .iter()
        .filter(|(_, _, conflict)| *conflict)
        .map(|(c, _, _)| {
            if c.kind == "kv" {
                format!("kv/{}", c.item_id)
            } else {
                format!("{}/{}", c.collection, c.item_id)
            }
        })
        .collect();
    if strategy == "fail" && !conflicted.is_empty() {
        audit(
            state,
            &fork.project,
            "merge_conflict",
            json!({"fork_id": fork_id, "conflicts": conflicted}),
        );
        return Err(format!(
            "合并冲突：{} 在分叉期间被主数据改过。先看 diff，再选 strategy=fork（分叉覆盖）或 main（保留主数据、跳过冲突行）",
            conflicted.join("、")
        ));
    }
    let mut applied = 0;
    let mut skipped = 0;
    for (c, current, conflict) in &plan {
        if *conflict && strategy == "main" {
            skipped += 1;
            continue;
        }
        if current == &c.fork {
            // Already equal (main independently made the same
            // change): record pre-merge as current so undo is a
            // no-op for this row rather than reverting others' work.
            mark_applied(state, fork_id, c, current);
            applied += 1;
            continue;
        }
        apply_value(state, &fork.project, c, &c.fork)?;
        mark_applied(state, fork_id, c, current);
        applied += 1;
    }
    set_status(state, fork_id, "merged");
    audit(
        state,
        &fork.project,
        "merged",
        json!({"fork_id": fork_id, "strategy": strategy, "applied": applied, "skipped": skipped}),
    );
    Ok(json!({
        "id": fork_id, "status": "merged", "strategy": strategy,
        "applied": applied, "skipped": skipped, "conflicts": conflicted,
    }))
}

fn mark_applied(state: &AppState, fork_id: &str, c: &Change, pre_merge: &Option<Value>) {
    let db = state.system_db.lock().expect("system db");
    let _ = db.execute(
        "UPDATE fork_changes SET pre_merge_value = ?5, applied = 1
         WHERE fork_id = ?1 AND kind = ?2 AND collection = ?3 AND item_id = ?4",
        rusqlite::params![
            fork_id,
            c.kind,
            c.collection,
            c.item_id,
            pre_merge.as_ref().map(|v| v.to_string())
        ],
    );
}

pub(crate) fn reject_fork(state: &AppState, fork_id: &str) -> Result<Value, String> {
    let fork = get_fork(state, fork_id).ok_or("分叉不存在")?;
    if fork.status != "open" {
        return Err(format!("分叉已{}，不能拒绝", fork.status));
    }
    set_status(state, fork_id, "rejected");
    audit(
        state,
        &fork.project,
        "rejected",
        json!({"fork_id": fork_id, "changes": changes(state, fork_id).len()}),
    );
    Ok(json!({"id": fork_id, "status": "rejected"}))
}

/// Undo a merged fork row by row: restore pre-merge values.
/// Refuses (unless force) when main has moved past the merged
/// value, so undo never silently clobbers newer edits.
pub(crate) fn undo_fork(state: &AppState, fork_id: &str, force: bool) -> Result<Value, String> {
    let fork = get_fork(state, fork_id).ok_or("分叉不存在")?;
    if fork.status != "merged" {
        return Err(format!("分叉状态是{}，只有已合并的能 undo", fork.status));
    }
    let cs: Vec<Change> = changes(state, fork_id)
        .into_iter()
        .filter(|c| c.applied)
        .collect();
    if !force {
        for c in &cs {
            let current = main_value(state, &fork.project, &c.kind, &c.collection, &c.item_id)?;
            if current != c.fork && current != c.pre_merge {
                return Err(format!(
                    "undo 冲突：{}/{} 合并后又被改过（当前值既不是合并值也不是合并前值）。确认要覆盖就带 force=true",
                    c.collection, c.item_id
                ));
            }
        }
    }
    let mut restored = 0;
    for c in &cs {
        apply_value(state, &fork.project, c, &c.pre_merge)?;
        restored += 1;
    }
    set_status(state, fork_id, "undone");
    audit(
        state,
        &fork.project,
        "undone",
        json!({"fork_id": fork_id, "restored": restored, "force": force}),
    );
    Ok(json!({"id": fork_id, "status": "undone", "restored": restored}))
}

// ---------------------------------------------------------------------------
// HTTP handlers (mounted under both master auth and console auth)
// ---------------------------------------------------------------------------

type ApiResult = Result<Json<Value>, (StatusCode, Json<ApiError>)>;

fn bad(e: String) -> (StatusCode, Json<ApiError>) {
    err(StatusCode::BAD_REQUEST, &e)
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    project: Option<String>,
    status: Option<String>,
}

pub(crate) async fn list(State(state): State<AppState>, Query(q): Query<ListQuery>) -> Json<Value> {
    let forks: Vec<Value> = list_forks(&state, q.project.as_deref(), q.status.as_deref())
        .iter()
        .map(|f| diff_view(&state, f))
        .collect();
    Json(json!({ "forks": forks }))
}

pub(crate) async fn create(State(state): State<AppState>, Json(req): Json<Value>) -> ApiResult {
    let project = req
        .get("project")
        .and_then(|v| v.as_str())
        .ok_or_else(|| bad("需要 project".into()))?;
    let source = req.get("source").and_then(|v| v.as_str()).unwrap_or("api");
    let title = req.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let fork = create_fork(&state, project, source, title).map_err(bad)?;
    Ok(Json(diff_view(&state, &fork)))
}

pub(crate) async fn detail(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let fork = get_fork(&state, &id).ok_or_else(|| err(StatusCode::NOT_FOUND, "分叉不存在"))?;
    Ok(Json(diff_view(&state, &fork)))
}

pub(crate) async fn write(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult {
    fork_write(&state, &id, &req).map(Json).map_err(bad)
}

/// One-shot agent write: create fork + apply write, return diff.
/// Used by the shell Agent (save-to-bitable) so agent writes are
/// reviewed as a diff in Console instead of landing directly.
pub(crate) async fn agent_write(
    State(state): State<AppState>,
    Json(req): Json<Value>,
) -> ApiResult {
    let project = req
        .get("project")
        .and_then(|v| v.as_str())
        .ok_or_else(|| bad("需要 project".into()))?;
    let title = req
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Agent 写入");
    let fork = create_fork(&state, project, "agent", title).map_err(bad)?;
    match fork_write(&state, &fork.id, &req) {
        Ok(diff) => Ok(Json(json!({
            "fork_id": fork.id, "status": "open", "diff": diff,
            "next_step": "已写入分叉，主数据未变。请在 Console「分叉审查」看 diff 后批准合并或拒绝。",
        }))),
        Err(e) => {
            let _ = reject_fork(&state, &fork.id);
            Err(bad(e))
        }
    }
}

pub(crate) async fn merge(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult {
    let strategy = req
        .get("strategy")
        .and_then(|v| v.as_str())
        .unwrap_or("fail");
    merge_fork(&state, &id, strategy).map(Json).map_err(|e| {
        if e.starts_with("合并冲突") {
            err(StatusCode::CONFLICT, &e)
        } else {
            bad(e)
        }
    })
}

pub(crate) async fn reject(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    reject_fork(&state, &id).map(Json).map_err(bad)
}

pub(crate) async fn undo(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<Value>,
) -> ApiResult {
    let force = req.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
    undo_fork(&state, &id, force).map(Json).map_err(|e| {
        if e.starts_with("undo 冲突") {
            err(StatusCode::CONFLICT, &e)
        } else {
            bad(e)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_diff_reports_added_removed_modified() {
        let base = Some(json!({"a": 1, "b": 2, "c": 3}));
        let fork = Some(json!({"a": 1, "b": 20, "d": 4}));
        let diff = field_diff(&base, &fork);
        assert_eq!(diff.len(), 3);
        assert!(
            diff.iter()
                .any(|d| d["field"] == "b" && d["change"] == "modified")
        );
        assert!(
            diff.iter()
                .any(|d| d["field"] == "c" && d["change"] == "removed")
        );
        assert!(
            diff.iter()
                .any(|d| d["field"] == "d" && d["change"] == "added")
        );
    }
}
