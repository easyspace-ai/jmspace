//! MCP access for external AI clients (Claude Code, Cursor, …).
//!
//! The stdio MCP server itself is the separate `jm-mcp` binary
//! (crates/jm-mcp): the client spawns it, it reads the master
//! token from the data dir and forwards tool calls to the
//! master-only endpoints here. The external AI never sees the
//! token, and every decision that matters — the on/off switch,
//! static validation, the pending-approval queue, the audit log —
//! lives in the daemon, so a compromised or buggy MCP client
//! cannot bypass them.
//!
//! Trust model (same principle as the sidebar write tools):
//! reads run directly; writes never take effect on their own.
//! `submit_app`, `write_data` and `create_task` only enqueue a
//! pending item; the user approves or rejects it in the shell
//! settings page (MCP section), and only approval applies it.
//! `write_data` additionally lands in a data fork (forks.rs):
//! the pending item and the fork are one review unit — approval
//! merges the fork (with conflict detection), rejection
//! discards it, and a merged fork can be undone per document
//! from the Console fork-review page. Passing `fork_id` from a
//! previous write_data appends to the same fork/pending item,
//! so a multi-write agent run is reviewed as one diff.
//! Submitted apps pass the exact same validation as AI-generated
//! apps (permission allowlist — never `functions`/`tasks` — plus
//! the single-file HTML static check) and are served with the
//! same restrictive CSP under source "mcp". MCP access is off by
//! default; while off, every tool call is refused.
//!
//! There is deliberately no `playground_eval` tool: MCP does not
//! run arbitrary JS in the daemon. The Playground in the shell is
//! the place for interactive code against the backend.

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use jm_contracts::{ApiError, AppManifest, JobCreateRequest, PLAYGROUND_PROJECT, valid_project_id};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};

use crate::appgen::{install_package, user_apps_dir, validate_generated};
use crate::{
    AppState, app_info, declared_permissions, err, random_hex, scan_manifests, unix_millis,
};

const MAX_PENDING: i64 = 100;
const MAX_READ_CHARS: usize = 100_000;

fn now_secs() -> i64 {
    (unix_millis() / 1000) as i64
}

/// Tables live in system.db next to jobs/approvals; created
/// lazily so existing installs upgrade without a migration step.
fn ensure_tables(state: &AppState) {
    let db = state.system_db.lock().expect("system db");
    let _ = db.execute_batch(
        "CREATE TABLE IF NOT EXISTS mcp_config (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS mcp_pending (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            summary TEXT NOT NULL,
            payload TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            created_at INTEGER NOT NULL,
            decided_at INTEGER,
            result TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE IF NOT EXISTS mcp_audit (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tool TEXT NOT NULL,
            args_summary TEXT NOT NULL DEFAULT '',
            ok INTEGER NOT NULL,
            result_summary TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL
        );",
    );
}

pub(crate) fn mcp_enabled(state: &AppState) -> bool {
    ensure_tables(state);
    let db = state.system_db.lock().expect("system db");
    db.query_row(
        "SELECT value FROM mcp_config WHERE key = 'enabled'",
        [],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_some_and(|v| v == "1")
}

fn audit(state: &AppState, tool: &str, args_summary: &str, ok: bool, result_summary: &str) {
    ensure_tables(state);
    let db = state.system_db.lock().expect("system db");
    let _ = db.execute(
        "INSERT INTO mcp_audit (tool, args_summary, ok, result_summary, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![
            tool,
            truncate(args_summary, 500),
            ok as i64,
            truncate(result_summary, 500),
            now_secs()
        ],
    );
    // Mirror into the unified log (summaries are already
    // size-redacted by args_summary / truncate).
    crate::logs::emit(
        state,
        if ok { "info" } else { "warn" },
        "mcp",
        None,
        format!("MCP {tool} {}", if ok { "成功" } else { "失败" }),
        serde_json::json!({
            "tool": tool, "ok": ok,
            "args": truncate(args_summary, 300),
            "result": truncate(result_summary, 300),
        }),
    );
    // Keep the log bounded; settings shows the recent tail.
    let _ = db.execute(
        "DELETE FROM mcp_audit WHERE id NOT IN
         (SELECT id FROM mcp_audit ORDER BY id DESC LIMIT 1000)",
        [],
    );
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

/// Argument summary for the audit log: HTML bodies and document
/// payloads are replaced by their size so the log stays readable
/// (and never becomes a second copy of app code / user data).
fn args_summary(args: &Value) -> String {
    let mut v = args.clone();
    if let Some(obj) = v.as_object_mut() {
        for key in ["html", "document", "value"] {
            if let Some(val) = obj.get(key) {
                let size = val.to_string().len();
                obj.insert(key.to_string(), json!(format!("<{size} bytes>")));
            }
        }
        if let Some(manifest) = obj.get_mut("manifest") {
            if let Some(m) = manifest.as_object_mut() {
                m.remove("html");
            }
        }
    }
    truncate(&v.to_string(), 500)
}

// ---------------------------------------------------------------------------
// Pending queue
// ---------------------------------------------------------------------------

struct PendingItem {
    id: String,
    kind: String,
    summary: String,
    payload: Value,
    status: String,
    created_at: i64,
}

fn pending_list(state: &AppState, only_pending: bool) -> Vec<PendingItem> {
    ensure_tables(state);
    let db = state.system_db.lock().expect("system db");
    let sql = if only_pending {
        "SELECT id, kind, summary, payload, status, created_at FROM mcp_pending
         WHERE status = 'pending' ORDER BY created_at"
    } else {
        "SELECT id, kind, summary, payload, status, created_at FROM mcp_pending
         ORDER BY created_at DESC LIMIT 50"
    };
    let Ok(mut stmt) = db.prepare(sql) else {
        return Vec::new();
    };
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?,
        ))
    });
    match rows {
        Ok(rows) => rows
            .flatten()
            .map(
                |(id, kind, summary, payload, status, created_at)| PendingItem {
                    id,
                    kind,
                    summary,
                    payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
                    status,
                    created_at,
                },
            )
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Public view of a pending item for the settings page: payload
/// detail (permissions, target project, value preview) without
/// dumping whole HTML/documents into the page.
fn pending_view(state: &AppState, item: &PendingItem) -> Value {
    let p = &item.payload;
    let detail = match item.kind.as_str() {
        "app_submit" => json!({
            "app_id": p.pointer("/manifest/id"),
            "name": p.pointer("/manifest/name"),
            "version": p.pointer("/manifest/version"),
            "permissions": p.pointer("/manifest/permissions"),
            "revise": p.get("revise"),
            "html_bytes": p.get("html").and_then(|h| h.as_str()).map(|h| h.len()),
        }),
        "data_write" => json!({
            "project": p.get("project"),
            "op": p.get("op"),
            "key": p.get("key"),
            "collection": p.get("collection"),
            "doc_id": p.get("id"),
            "preview": truncate(
                &p.get("value").or_else(|| p.get("document"))
                    .map(|v| v.to_string()).unwrap_or_default(),
                300,
            ),
            "fork_id": p.get("fork_id"),
            "fork": p.get("fork_id").and_then(|v| v.as_str())
                .and_then(|id| crate::forks::get_fork(state, id))
                .map(|f| crate::forks::diff_view(state, &f)),
        }),
        "task_create" => json!({
            "project": p.get("project"),
            "name": p.pointer("/job/name"),
            "kind": p.pointer("/job/kind"),
            "schedule": p.pointer("/job/schedule"),
            "params": p.pointer("/job/params"),
        }),
        _ => json!({}),
    };
    json!({
        "id": item.id,
        "kind": item.kind,
        "summary": item.summary,
        "status": item.status,
        "created_at": item.created_at,
        "detail": detail,
    })
}

fn enqueue(state: &AppState, kind: &str, summary: &str, payload: &Value) -> Result<String, String> {
    ensure_tables(state);
    let db = state.system_db.lock().expect("system db");
    let count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM mcp_pending WHERE status = 'pending'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if count >= MAX_PENDING {
        return Err(format!(
            "待批准队列已满（{MAX_PENDING} 条），请先在 jmspace 设置「MCP」区处理"
        ));
    }
    let id = format!("mcp-{}-{}", unix_millis(), random_hex(4));
    db.execute(
        "INSERT INTO mcp_pending (id, kind, summary, payload, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![id, kind, summary, payload.to_string(), now_secs()],
    )
    .map_err(|e| e.to_string())?;
    Ok(id)
}

// ---------------------------------------------------------------------------
// Tool implementations. Each returns Ok(result JSON) or Err(message
// shown to the external AI). Writes only enqueue.
// ---------------------------------------------------------------------------

fn require_project(state: &AppState, project: &str) -> Result<(), String> {
    if !valid_project_id(project) {
        return Err(format!("project id 不合法：{project:?}"));
    }
    if project == PLAYGROUND_PROJECT || state.manifests().iter().any(|m| m.id == project) {
        Ok(())
    } else {
        Err(format!(
            "project「{project}」不是已安装 APP（先用 list_apps 看已装 APP；沙盒项目是 playground）"
        ))
    }
}

fn tool_list_apps(state: &AppState, headers: &HeaderMap) -> Result<Value, String> {
    let apps: Vec<Value> = state
        .manifests()
        .iter()
        .map(|m| {
            let info = app_info(state, m, headers);
            json!({
                "id": info.id,
                "name": info.name,
                "version": info.version,
                "description": info.description,
                "source": info.source,
                "built": info.built,
                "entry_url": info.entry_url,
                "permissions": info.permissions,
                "approved_permissions": info.approved_permissions,
                "pending_permissions": info.pending_permissions,
                "approval_state": info.approval_state,
            })
        })
        .collect();
    Ok(json!({ "apps": apps }))
}

fn tool_app_status(state: &AppState, headers: &HeaderMap, args: &Value) -> Result<Value, String> {
    let app_id = args
        .get("app_id")
        .and_then(|v| v.as_str())
        .ok_or("app_status 需要 app_id")?;
    let pending: Vec<Value> = pending_list(state, true)
        .iter()
        .filter(|i| {
            i.kind == "app_submit"
                && i.payload.pointer("/manifest/id").and_then(|v| v.as_str()) == Some(app_id)
        })
        .map(|i| pending_view(state, i))
        .collect();
    match state.manifests().into_iter().find(|m| m.id == app_id) {
        Some(m) => {
            let info = app_info(state, &m, headers);
            Ok(json!({
                "installed": true,
                "app": serde_json::to_value(&info).unwrap_or_default(),
                "pending_submissions": pending,
            }))
        }
        None => Ok(json!({
            "installed": false,
            "app_id": app_id,
            "pending_submissions": pending,
            "hint": if pending.is_empty() {
                "未安装，也没有待批准提交"
            } else {
                "已提交，等待用户在 jmspace 设置「MCP」区批准"
            },
        })),
    }
}

fn tool_submit_app(state: &AppState, args: &Value) -> Result<Value, String> {
    // Accept {manifest: {...}, html} or flat fields; the skill
    // teaches the manifest+html shape.
    let manifest_in = args
        .get("manifest")
        .cloned()
        .unwrap_or_else(|| args.clone());
    let html = args
        .get("html")
        .and_then(|v| v.as_str())
        .or_else(|| manifest_in.get("html").and_then(|v| v.as_str()))
        .ok_or("submit_app 需要 html（完整单文件页面）")?
        .to_string();
    let mut candidate = manifest_in.clone();
    if let Some(obj) = candidate.as_object_mut() {
        obj.insert("html".to_string(), json!(html));
    }
    let id = candidate
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let builtin_ids: Vec<String> = scan_manifests(&state.apps_dir)
        .into_iter()
        .map(|m| m.id)
        .collect();
    // Revise target: an installed user/AI/MCP app with the same id.
    let existing = scan_manifests(&user_apps_dir(state))
        .into_iter()
        .find(|m| m.id == id);
    let (mut manifest, html) = validate_generated(&candidate, &builtin_ids, existing.as_ref())?;
    manifest.source = "mcp".to_string();
    // A newer submission for the same app supersedes an undecided
    // older one, so the queue never holds two versions to choose.
    ensure_tables(state);
    {
        let db = state.system_db.lock().expect("system db");
        let _ = db.execute(
            "UPDATE mcp_pending SET status = 'superseded', decided_at = ?2
             WHERE status = 'pending' AND kind = 'app_submit'
               AND json_extract(payload, '$.manifest.id') = ?1",
            rusqlite::params![manifest.id, now_secs()],
        );
    }
    let revise = existing.is_some();
    let summary = format!(
        "{} APP「{}」（{} v{}，权限 {}）",
        if revise { "改版" } else { "安装新" },
        manifest.name,
        manifest.id,
        manifest.version,
        declared_permissions(&manifest).join("/")
    );
    let payload = json!({
        "manifest": serde_json::to_value(&manifest).unwrap_or_default(),
        "html": html,
        "revise": revise,
    });
    let pending_id = enqueue(state, "app_submit", &summary, &payload)?;
    Ok(json!({
        "status": "pending_approval",
        "pending_id": pending_id,
        "app_id": manifest.id,
        "name": manifest.name,
        "version": manifest.version,
        "permissions": manifest.permissions,
        "revise": revise,
        "next_step": "已进入待批准队列，不会直接启用。请让用户打开 jmspace 设置 → MCP 区，查看权限后点「批准」；批准后 APP 出现在启动器。用 app_status 查询结果。",
    }))
}

fn cap_read(value: Value) -> Value {
    let raw = value.to_string();
    if raw.chars().count() <= MAX_READ_CHARS {
        value
    } else {
        json!({
            "truncated": true,
            "preview": truncate(&raw, MAX_READ_CHARS),
            "hint": "结果过大已截断，请缩小范围（指定 key/collection/id）再读",
        })
    }
}

fn tool_read_data(state: &AppState, args: &Value) -> Result<Value, String> {
    let project = args
        .get("project")
        .and_then(|v| v.as_str())
        .ok_or("read_data 需要 project")?;
    require_project(state, project)?;
    let fork_id = args.get("fork_id").and_then(|v| v.as_str());
    if let Some(id) = fork_id {
        let fork =
            crate::forks::get_fork(state, id).ok_or_else(|| format!("fork_id「{id}」不存在"))?;
        if fork.project != project {
            return Err("fork_id 与 project 不一致".into());
        }
    }
    let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("kv");
    let result = match kind {
        "kv" => match args.get("key").and_then(|v| v.as_str()) {
            Some(key) => {
                if let Some(id) = fork_id {
                    if let Some(view) = crate::forks::fork_overlay(state, id, "kv", "", key) {
                        return Ok(cap_read(json!({
                            "project": project, "key": key, "fork_id": id, "value": view,
                        })));
                    }
                }
                let raw = state
                    .with_db(project, |conn| {
                        conn.query_row("SELECT value FROM kv WHERE key = ?1", [key], |row| {
                            row.get::<_, String>(0)
                        })
                        .optional()
                        .map_err(|e| e.to_string())
                    })
                    .map_err(|(_, e)| e.0.error)?;
                match raw {
                    Some(raw) => json!({
                        "project": project, "key": key,
                        "value": serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null),
                    }),
                    None => return Err(format!("kv key「{key}」不存在")),
                }
            }
            None => {
                let keys = state
                    .with_db(project, |conn| {
                        let mut stmt = conn
                            .prepare("SELECT key FROM kv ORDER BY key")
                            .map_err(|e| e.to_string())?;
                        let rows = stmt
                            .query_map([], |row| row.get::<_, String>(0))
                            .map_err(|e| e.to_string())?;
                        rows.collect::<Result<Vec<_>, _>>()
                            .map_err(|e| e.to_string())
                    })
                    .map_err(|(_, e)| e.0.error)?;
                json!({ "project": project, "keys": keys })
            }
        },
        "collection" => {
            let collection = args
                .get("collection")
                .and_then(|v| v.as_str())
                .ok_or("read_data kind=collection 需要 collection")?;
            if !valid_project_id(collection) {
                return Err(format!("collection 名不合法：{collection:?}"));
            }
            match args.get("id").and_then(|v| v.as_str()) {
                Some(id) => {
                    if let Some(fid) = fork_id {
                        if let Some(view) =
                            crate::forks::fork_overlay(state, fid, "doc", collection, id)
                        {
                            return Ok(cap_read(json!({
                                "project": project, "collection": collection, "id": id,
                                "fork_id": fid, "document": view,
                            })));
                        }
                    }
                    let raw = state
                        .with_db(project, |conn| {
                            conn.query_row(
                                "SELECT doc FROM documents WHERE collection = ?1 AND id = ?2",
                                rusqlite::params![collection, id],
                                |row| row.get::<_, String>(0),
                            )
                            .optional()
                            .map_err(|e| e.to_string())
                        })
                        .map_err(|(_, e)| e.0.error)?;
                    match raw {
                        Some(raw) => json!({
                            "project": project, "collection": collection, "id": id,
                            "document": serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null),
                        }),
                        None => return Err(format!("文档 {collection}/{id} 不存在")),
                    }
                }
                None => {
                    let limit = args
                        .get("limit")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(100)
                        .clamp(1, 500);
                    let documents = state
                        .with_db(project, |conn| {
                            let mut stmt = conn
                                .prepare(
                                    "SELECT doc FROM documents WHERE collection = ?1
                                     ORDER BY updated_at, id LIMIT ?2",
                                )
                                .map_err(|e| e.to_string())?;
                            let rows = stmt
                                .query_map(rusqlite::params![collection, limit as i64], |row| {
                                    row.get::<_, String>(0)
                                })
                                .map_err(|e| e.to_string())?;
                            rows.map(|r| {
                                r.map_err(|e| e.to_string()).map(|raw| {
                                    serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null)
                                })
                            })
                            .collect::<Result<Vec<_>, _>>()
                        })
                        .map_err(|(_, e)| e.0.error)?;
                    json!({
                        "project": project, "collection": collection,
                        "documents": documents,
                    })
                }
            }
        }
        other => {
            return Err(format!(
                "read_data kind 只能是 kv/collection，收到 {other:?}"
            ));
        }
    };
    Ok(cap_read(result))
}

fn tool_write_data(state: &AppState, args: &Value) -> Result<Value, String> {
    let project = args
        .get("project")
        .and_then(|v| v.as_str())
        .ok_or("write_data 需要 project")?
        .to_string();
    require_project(state, &project)?;
    let op = args
        .get("op")
        .and_then(|v| v.as_str())
        .ok_or("write_data 需要 op（kv_put/kv_delete/doc_put/doc_delete）")?
        .to_string();
    let summary = match op.as_str() {
        "kv_put" => {
            let key = args
                .get("key")
                .and_then(|v| v.as_str())
                .ok_or("kv_put 需要 key")?;
            if args.get("value").is_none() {
                return Err("kv_put 需要 value（任意 JSON）".into());
            }
            format!("写 {project} 的 KV「{key}」")
        }
        "kv_delete" => {
            let key = args
                .get("key")
                .and_then(|v| v.as_str())
                .ok_or("kv_delete 需要 key")?;
            format!("删 {project} 的 KV「{key}」")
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
                .ok_or("doc_put 需要 document（JSON 对象）")?;
            if !doc.is_object() {
                return Err("document 必须是 JSON 对象".into());
            }
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .or_else(|| doc.get("id").and_then(|v| v.as_str()))
                .ok_or("doc_put 需要 id（参数 id 或 document.id）")?;
            format!("写 {project} 的文档 {collection}/{id}")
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
            format!("删 {project} 的文档 {collection}/{id}")
        }
        other => {
            return Err(format!(
                "write_data op 只能是 kv_put/kv_delete/doc_put/doc_delete，收到 {other:?}"
            ));
        }
    };
    if args.to_string().len() > 200_000 {
        return Err("写入内容过大（>200KB）".into());
    }
    // Fork flow: the write lands in a data fork immediately,
    // main data is untouched. The pending item and the fork are
    // the same review unit — approval merges, rejection
    // discards. fork_id appends to an existing open fork so a
    // multi-write run is reviewed as one diff / one pending item.
    let (fork_id, reused) = match args.get("fork_id").and_then(|v| v.as_str()) {
        Some(id) => {
            let fork = crate::forks::get_fork(state, id)
                .ok_or_else(|| format!("fork_id「{id}」不存在"))?;
            if fork.project != project {
                return Err(format!(
                    "fork_id「{id}」属于 project「{}」，与本次写入不一致",
                    fork.project
                ));
            }
            if fork.status != "open" {
                return Err(format!(
                    "分叉已{}，不能追加写入；不带 fork_id 重新 write_data",
                    fork.status
                ));
            }
            (id.to_string(), true)
        }
        None => {
            let fork = crate::forks::create_fork(state, &project, "mcp", &summary)?;
            (fork.id, false)
        }
    };
    let diff = crate::forks::fork_write(state, &fork_id, args)?;
    let mut payload = args.clone();
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("fork_id".to_string(), json!(fork_id));
    }
    let pending_id = if reused {
        // Reuse the still-pending item for this fork.
        let existing = pending_list(state, true).into_iter().find(|i| {
            i.kind == "data_write"
                && i.payload.get("fork_id").and_then(|v| v.as_str()) == Some(&fork_id)
        });
        match existing {
            Some(item) => {
                let db = state.system_db.lock().expect("system db");
                let _ = db.execute(
                    "UPDATE mcp_pending SET summary = ?2 WHERE id = ?1",
                    rusqlite::params![
                        item.id,
                        format!("分叉写入 {}（{} 处变更）", project, diff["change_count"])
                    ],
                );
                item.id
            }
            None => enqueue(state, "data_write", &summary, &payload)?,
        }
    } else {
        enqueue(state, "data_write", &summary, &payload)?
    };
    Ok(json!({
        "status": "pending_approval",
        "pending_id": pending_id,
        "fork_id": fork_id,
        "summary": summary,
        "diff": diff,
        "next_step": "已写入数据分叉，主数据未变。请让用户在 jmspace 设置 → MCP 区（或 Console「分叉审查」）看 diff 后批准合并；批准前 read_data 读主数据仍是旧值，read_data 带 fork_id 可读分叉视图。后续写入带上 fork_id 可追加到同一分叉一起审查。合并后可在 Console 逐文档 undo。",
    }))
}

fn tool_list_tasks(state: &AppState, args: &Value) -> Result<Value, String> {
    let project = args.get("project").and_then(|v| v.as_str());
    if let Some(p) = project {
        require_project(state, p)?;
    }
    let jobs = crate::tasks::list_jobs(state, project)?;
    Ok(json!({ "jobs": serde_json::to_value(&jobs).unwrap_or_default() }))
}

fn tool_create_task(state: &AppState, args: &Value) -> Result<Value, String> {
    let project = args
        .get("project")
        .and_then(|v| v.as_str())
        .ok_or("create_task 需要 project")?
        .to_string();
    require_project(state, &project)?;
    let job: JobCreateRequest = serde_json::from_value(
        args.get("job").cloned().unwrap_or_else(|| args.clone()),
    )
    .map_err(|e| format!("create_task job 参数不合法：{e}（需要 name/kind/schedule/params）"))?;
    crate::tasks::validate_job(&job.name, &job.kind, &job.schedule, &job.params)?;
    let summary = format!(
        "为 {project} 创建{}任务「{}」",
        if job.kind == "crawl" {
            "爬虫"
        } else {
            "函数"
        },
        job.name
    );
    let payload = json!({
        "project": project,
        "job": serde_json::to_value(&job).unwrap_or_default(),
    });
    let pending_id = enqueue(state, "task_create", &summary, &payload)?;
    Ok(json!({
        "status": "pending_approval",
        "pending_id": pending_id,
        "summary": summary,
        "next_step": "任务尚未创建。请让用户在 jmspace 设置 → MCP 区批准；运行前 daemon 还会复检 APP 的 tasks 权限。",
    }))
}

fn dispatch(
    state: &AppState,
    headers: &HeaderMap,
    tool: &str,
    args: &Value,
) -> Result<Value, String> {
    match tool {
        "list_apps" => tool_list_apps(state, headers),
        "app_status" => tool_app_status(state, headers, args),
        "submit_app" => tool_submit_app(state, args),
        "read_data" => tool_read_data(state, args),
        "write_data" => tool_write_data(state, args),
        "list_tasks" => tool_list_tasks(state, args),
        "create_task" => tool_create_task(state, args),
        other => Err(format!(
            "未知工具 {other:?}（可用：list_apps/app_status/submit_app/read_data/write_data/list_tasks/create_task）"
        )),
    }
}

// ---------------------------------------------------------------------------
// HTTP endpoints (master only; mounted under master_auth)
// ---------------------------------------------------------------------------

/// `POST /api/mcp/call` {tool, arguments} — the jm-mcp stdio
/// server forwards every tools/call here. Result is always
/// `{ok, result|error}` so the MCP layer can map it to a tool
/// result without HTTP-status guessing. Every call is audited,
/// including refused ones.
pub(crate) async fn mcp_call(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Json<Value> {
    let tool = req
        .get("tool")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let args = req.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let summary = args_summary(&args);
    if !mcp_enabled(&state) {
        let msg = "jmspace 的 MCP 访问未开启：请让用户打开 jmspace 设置 → MCP 区，打开开关后再试";
        audit(&state, &tool, &summary, false, msg);
        return Json(json!({ "ok": false, "error": msg }));
    }
    match dispatch(&state, &headers, &tool, &args) {
        Ok(result) => {
            audit(
                &state,
                &tool,
                &summary,
                true,
                &truncate(&result.to_string(), 300),
            );
            Json(json!({ "ok": true, "result": result }))
        }
        Err(e) => {
            audit(&state, &tool, &summary, false, &e);
            Json(json!({ "ok": false, "error": e }))
        }
    }
}

/// `GET /api/mcp/status` — settings page snapshot: switch state,
/// pending queue, recent audit records.
pub(crate) async fn mcp_status(State(state): State<AppState>) -> Json<Value> {
    ensure_tables(&state);
    let pending: Vec<Value> = pending_list(&state, true)
        .iter()
        .map(|i| pending_view(&state, i))
        .collect();
    let audit_rows: Vec<Value> = {
        let db = state.system_db.lock().expect("system db");
        let mut out = Vec::new();
        if let Ok(mut stmt) = db.prepare(
            "SELECT tool, args_summary, ok, result_summary, created_at
             FROM mcp_audit ORDER BY id DESC LIMIT 30",
        ) {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            }) {
                for (tool, args, ok, result, at) in rows.flatten() {
                    out.push(json!({
                        "tool": tool,
                        "args_summary": args,
                        "ok": ok != 0,
                        "result_summary": result,
                        "created_at": at,
                    }));
                }
            }
        }
        out
    };
    Json(json!({
        "enabled": mcp_enabled(&state),
        "pending": pending,
        "audit": audit_rows,
    }))
}

/// `POST /api/mcp/config` {enabled} — settings switch.
pub(crate) async fn mcp_config(
    State(state): State<AppState>,
    Json(req): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let enabled = req
        .get("enabled")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "需要 enabled 布尔值"))?;
    ensure_tables(&state);
    {
        let db = state.system_db.lock().expect("system db");
        db.execute(
            "INSERT INTO mcp_config (key, value) VALUES ('enabled', ?1)
             ON CONFLICT(key) DO UPDATE SET value = ?1",
            [if enabled { "1" } else { "0" }],
        )
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    }
    audit(
        &state,
        "mcp_config",
        &format!("enabled={enabled}"),
        true,
        if enabled {
            "MCP 已开启"
        } else {
            "MCP 已关闭"
        },
    );
    Ok(Json(json!({ "enabled": enabled })))
}

fn apply_pending(state: &AppState, item: &PendingItem) -> Result<String, String> {
    let p = &item.payload;
    match item.kind.as_str() {
        "app_submit" => {
            let manifest: AppManifest =
                serde_json::from_value(p.get("manifest").cloned().ok_or("待批准项缺 manifest")?)
                    .map_err(|e| format!("manifest 损坏：{e}"))?;
            let html = p
                .get("html")
                .and_then(|v| v.as_str())
                .ok_or("待批准项缺 html")?;
            // Re-validate at approval time (payload sat in the DB).
            let builtin_ids: Vec<String> = scan_manifests(&state.apps_dir)
                .into_iter()
                .map(|m| m.id)
                .collect();
            if builtin_ids.iter().any(|b| b == &manifest.id) {
                return Err("app id 与内置 APP 冲突，拒绝安装".into());
            }
            let existing = scan_manifests(&user_apps_dir(state))
                .into_iter()
                .find(|m| m.id == manifest.id);
            let candidate = json!({
                "id": manifest.id,
                "name": manifest.name,
                "description": manifest.description,
                "icon": manifest.icon,
                "color": manifest.color,
                "permissions": manifest.permissions,
                "html": html,
            });
            let (mut checked, html) =
                validate_generated(&candidate, &builtin_ids, existing.as_ref())?;
            checked.source = "mcp".to_string();
            // Keep the version the user saw in the queue.
            checked.version = manifest.version.clone();
            let backup = install_package(state, &checked, &html)?;
            Ok(format!(
                "APP「{}」v{} 已安装{}，权限已批准",
                checked.name,
                checked.version,
                if backup {
                    "（旧版已备份，可回滚）"
                } else {
                    ""
                }
            ))
        }
        "data_write" => {
            if let Some(fork_id) = p.get("fork_id").and_then(|v| v.as_str()) {
                let merged = crate::forks::merge_fork(state, fork_id, "fail")?;
                return Ok(format!(
                    "分叉已合并（{} 处变更生效）：{}。如需撤销，Console「分叉审查」可逐文档 undo。",
                    merged["applied"], item.summary
                ));
            }
            let project = p
                .get("project")
                .and_then(|v| v.as_str())
                .ok_or("缺 project")?;
            require_project(state, project)?;
            let op = p.get("op").and_then(|v| v.as_str()).unwrap_or_default();
            let map_err = |e: (StatusCode, Json<ApiError>)| e.1.0.error;
            match op {
                "kv_put" => {
                    let key = p.get("key").and_then(|v| v.as_str()).ok_or("缺 key")?;
                    let value = p.get("value").ok_or("缺 value")?;
                    crate::kv_set(state, project, key, value, None).map_err(map_err)?;
                }
                "kv_delete" => {
                    let key = p.get("key").and_then(|v| v.as_str()).ok_or("缺 key")?;
                    crate::kv_remove(state, project, key, None).map_err(map_err)?;
                }
                "doc_put" => {
                    let collection = p
                        .get("collection")
                        .and_then(|v| v.as_str())
                        .ok_or("缺 collection")?;
                    let doc = p.get("document").ok_or("缺 document")?;
                    let id = p
                        .get("id")
                        .and_then(|v| v.as_str())
                        .or_else(|| doc.get("id").and_then(|v| v.as_str()))
                        .ok_or("缺 id")?;
                    crate::upsert_doc(state, project, collection, id, doc).map_err(map_err)?;
                }
                "doc_delete" => {
                    let collection = p
                        .get("collection")
                        .and_then(|v| v.as_str())
                        .ok_or("缺 collection")?;
                    let id = p.get("id").and_then(|v| v.as_str()).ok_or("缺 id")?;
                    crate::remove_doc(state, project, collection, id, None).map_err(map_err)?;
                }
                other => return Err(format!("未知 data_write op {other:?}")),
            }
            Ok(format!("数据写入已落盘：{}", item.summary))
        }
        "task_create" => {
            let project = p
                .get("project")
                .and_then(|v| v.as_str())
                .ok_or("缺 project")?;
            require_project(state, project)?;
            let job: JobCreateRequest =
                serde_json::from_value(p.get("job").cloned().ok_or("缺 job")?)
                    .map_err(|e| format!("job 参数损坏：{e}"))?;
            let created = crate::tasks::create_job(state, project, &job, "mcp")?;
            Ok(format!("任务「{}」已创建（{}）", created.name, created.id))
        }
        other => Err(format!("未知待批准类型 {other:?}")),
    }
}

/// `POST /api/mcp/pending/{id}/approve|reject` — the user's
/// decision in settings. Approval applies the item; rejection
/// discards it. Both are audited.
pub(crate) async fn mcp_pending_decision(
    State(state): State<AppState>,
    Path((id, decision)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    ensure_tables(&state);
    let item = pending_list(&state, false)
        .into_iter()
        .find(|i| i.id == id)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "待批准项不存在"))?;
    if item.status != "pending" {
        return Err(err(
            StatusCode::CONFLICT,
            &format!("该项已处理（{}），不能重复决定", item.status),
        ));
    }
    let (status, result) = match decision.as_str() {
        "approve" => match apply_pending(&state, &item) {
            Ok(msg) => ("approved", msg),
            Err(e) => {
                audit(&state, "pending_approve", &item.summary, false, &e);
                return Err(err(StatusCode::BAD_REQUEST, &format!("批准执行失败：{e}")));
            }
        },
        "reject" => {
            if item.kind == "data_write" {
                if let Some(fork_id) = item.payload.get("fork_id").and_then(|v| v.as_str()) {
                    let _ = crate::forks::reject_fork(&state, fork_id);
                }
            }
            ("rejected", "已拒绝，分叉已丢弃，未生效".to_string())
        }
        other => {
            return Err(err(
                StatusCode::BAD_REQUEST,
                &format!("decision 只能是 approve/reject，收到 {other:?}"),
            ));
        }
    };
    {
        let db = state.system_db.lock().expect("system db");
        let _ = db.execute(
            "UPDATE mcp_pending SET status = ?2, decided_at = ?3, result = ?4 WHERE id = ?1",
            rusqlite::params![id, status, now_secs(), result],
        );
    }
    audit(
        &state,
        if decision == "approve" {
            "pending_approve"
        } else {
            "pending_reject"
        },
        &item.summary,
        true,
        &result,
    );
    Ok(Json(json!({
        "id": id,
        "status": status,
        "result": result,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_summary_redacts_bodies() {
        let args = json!({
            "manifest": {"id": "crm", "html": "<html>secret</html>"},
            "html": "<html>big</html>",
            "document": {"name": "张三"},
        });
        let s = args_summary(&args);
        assert!(!s.contains("secret"));
        assert!(!s.contains("张三"));
        assert!(s.contains("bytes"));
        assert!(s.contains("crm"));
    }
}
