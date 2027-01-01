//! Field query + full-text search over document collections
//! (night slice 8; BaaS roadmap item 6).
//!
//! Query API: `POST /api/projects/{p}/collections/{c}/query`
//!   { "where": [{"field": "addr.city", "op": "eq", "value": "上海"},
//!               {"field": "amount", "op": "gte", "value": 100}],
//!     "orderBy": [{"field": "amount", "dir": "desc"}],
//!     "limit": 50, "offset": 0 }
//!   -> { project, collection, documents, count, limit, offset }
//! `count` is the total number of matches (before paging).
//! Ops: eq / ne / gt / gte / lt / lte / contains / in.
//! Field paths are dotted (`a.b.c`, numeric segments index arrays).
//!
//! Injection safety: operators and sort directions come from a
//! fixed whitelist; field paths are validated segment by segment
//! and passed to `json_extract` as a *bound parameter*; every
//! comparison value is a bound parameter. No user input is ever
//! spliced into SQL text. Comparisons are type-guarded: a numeric
//! condition only matches JSON numbers, a string condition only
//! JSON strings (SQLite would otherwise order text above numbers
//! and silently match across types). `ne` also matches documents
//! where the field is absent; every other op requires presence.
//! `contains` is substring for strings and element membership for
//! arrays. `in` takes 1..=100 scalar values.
//!
//! Search API: `POST /api/projects/{p}/collections/{c}/search`
//!   { "q": "客户 管理", "limit": 50, "offset": 0 }
//!   -> same shape, ranked by FTS5 bm25.
//!
//! FTS design: one FTS5 virtual table per project DB,
//! `documents_fts(collection, doc_id, text)` with the trigram
//! tokenizer, rowid == documents.rowid. `text` is every string
//! value in the document (recursively) joined by spaces.
//!
//! Tokenizer trade-off (Chinese): unicode61 treats a run of CJK
//! characters as a single token, so substring search over Chinese
//! text fails unless the text is pre-segmented (jieba-style
//! segmentation needs a dictionary dependency and still misses
//! names/compounds). Trigram indexes every 3-character window:
//! substring search works for Chinese and partial Latin words
//! alike, at the cost of a larger index (~3x text) and a minimum
//! term length of 3 characters. Terms shorter than 3 chars
//! (e.g. a 2-char Chinese word) fall back to an `instr()` scan
//! over the extracted text — correct, just unindexed; fine at
//! local-base scale. Multi-term queries are ANDed.
//!
//! Index maintenance: every document write funnels through
//! `upsert_doc_origin` / `remove_doc` in main.rs, which update
//! the FTS row in the same connection. On project DB open,
//! `ensure_schema` creates the table and backfills/rebuilds when
//! the row counts disagree (pre-FTS databases, restored old
//! backups, external edits).

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use rusqlite::{Connection, types::Value as SqlValue};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{AppState, check_collection, err};
use jm_contracts::ApiError;

type ApiResult<T> = Result<T, (StatusCode, Json<ApiError>)>;

const MAX_LIMIT: i64 = 1000;
const DEFAULT_LIMIT: i64 = 100;
const MAX_WHERE: usize = 32;
const MAX_IN: usize = 100;

// ---------------------------------------------------------------------------
// Schema + index maintenance
// ---------------------------------------------------------------------------

/// Create the FTS table if needed and backfill/rebuild the index
/// when it disagrees with `documents` (stock/legacy databases).
/// Called once per project DB open from `AppState::with_db`.
pub(crate) fn ensure_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS documents_fts USING fts5(
            collection UNINDEXED,
            doc_id UNINDEXED,
            text,
            tokenize = 'trigram'
        );",
    )
    .map_err(|e| e.to_string())?;
    let docs: i64 = conn
        .query_row("SELECT COUNT(*) FROM documents", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let indexed: i64 = conn
        .query_row("SELECT COUNT(*) FROM documents_fts", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if docs != indexed {
        rebuild_index(conn)?;
    }
    Ok(())
}

fn rebuild_index(conn: &Connection) -> Result<(), String> {
    // One transaction: per-row autocommit fsync makes a 10k-doc
    // backfill take seconds.
    conn.execute_batch("BEGIN").map_err(|e| e.to_string())?;
    let result = rebuild_index_inner(conn);
    match result {
        Ok(()) => conn.execute_batch("COMMIT").map_err(|e| e.to_string()),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

fn rebuild_index_inner(conn: &Connection) -> Result<(), String> {
    conn.execute("DELETE FROM documents_fts", [])
        .map_err(|e| e.to_string())?;
    let rows: Vec<(i64, String, String, String)> = {
        let mut stmt = conn
            .prepare("SELECT rowid, collection, id, doc FROM documents")
            .map_err(|e| e.to_string())?;
        let mapped = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    let mut stmt = conn
        .prepare(
            "INSERT INTO documents_fts (rowid, collection, doc_id, text)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .map_err(|e| e.to_string())?;
    for (rowid, collection, id, raw) in rows {
        let doc: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        stmt.execute(rusqlite::params![rowid, collection, id, extract_text(&doc)])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Every string value in the document, recursively, space-joined.
/// Keys are not indexed (search is over content); numbers/bools
/// are left to field query.
pub(crate) fn extract_text(doc: &Value) -> String {
    let mut parts: Vec<&str> = Vec::new();
    fn walk<'a>(v: &'a Value, parts: &mut Vec<&'a str>) {
        match v {
            Value::String(s) => parts.push(s),
            Value::Array(items) => items.iter().for_each(|i| walk(i, parts)),
            Value::Object(map) => map.values().for_each(|i| walk(i, parts)),
            _ => {}
        }
    }
    walk(doc, &mut parts);
    parts.join(" ")
}

/// Sync the FTS row after an upsert. `rowid` is documents.rowid.
pub(crate) fn index_upsert(
    conn: &Connection,
    rowid: i64,
    collection: &str,
    id: &str,
    document: &Value,
) -> Result<(), String> {
    conn.execute("DELETE FROM documents_fts WHERE rowid = ?1", [rowid])
        .map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO documents_fts (rowid, collection, doc_id, text)
         VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![rowid, collection, id, extract_text(document)],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn index_remove(conn: &Connection, rowid: i64) -> Result<(), String> {
    conn.execute("DELETE FROM documents_fts WHERE rowid = ?1", [rowid])
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Field query
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub(crate) struct WhereClause {
    pub field: String,
    pub op: String,
    #[serde(default)]
    pub value: Value,
}

#[derive(Debug, Deserialize)]
pub(crate) struct OrderClause {
    pub field: String,
    #[serde(default)]
    pub dir: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct QueryRequest {
    #[serde(default, rename = "where")]
    pub where_: Vec<WhereClause>,
    #[serde(default, rename = "orderBy")]
    pub order_by: Vec<OrderClause>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub offset: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct SearchRequest {
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub offset: Option<i64>,
}

/// Validate a dotted field path and render the JSON path handed
/// to json_extract as a bound parameter. Segments are
/// [A-Za-z0-9_]+ (numeric = array index); anything else — quotes,
/// `$`, brackets, spaces — is rejected, so the path can never
/// break out of the parameter.
fn json_path(field: &str) -> Result<String, String> {
    let segments: Vec<&str> = field.split('.').collect();
    if segments.is_empty() || segments.len() > 8 {
        return Err(format!("invalid field path: {field}"));
    }
    let mut path = String::from("$");
    for seg in segments {
        if seg.is_empty()
            || seg.len() > 64
            || !seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(format!("invalid field path: {field}"));
        }
        if seg.chars().all(|c| c.is_ascii_digit()) {
            path.push_str(&format!("[{seg}]"));
        } else {
            path.push_str(&format!(".{seg}"));
        }
    }
    Ok(path)
}

fn scalar_param(value: &Value) -> Result<SqlValue, String> {
    match value {
        Value::Null => Ok(SqlValue::Null),
        Value::Bool(b) => Ok(SqlValue::Integer(i64::from(*b))),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(SqlValue::Integer(i))
            } else if let Some(f) = n.as_f64() {
                Ok(SqlValue::Real(f))
            } else {
                Err("unsupported number".into())
            }
        }
        Value::String(s) => Ok(SqlValue::Text(s.clone())),
        _ => Err("comparison value must be a scalar".into()),
    }
}

/// json_type guard matching the value's JSON type category.
fn type_guard(value: &Value) -> &'static str {
    match value {
        Value::Number(_) => "IN ('integer', 'real')",
        Value::String(_) => "= 'text'",
        Value::Bool(_) => "IN ('true', 'false')",
        _ => "= 'null'",
    }
}

/// Build one WHERE fragment + bound params. `extract`/`jtype` are
/// fixed SQL templates with a `?` placeholder for the JSON path.
fn where_fragment(clause: &WhereClause) -> Result<(String, Vec<SqlValue>), String> {
    let path = json_path(&clause.field)?;
    let extract = "json_extract(doc, ?)";
    let jtype = "json_type(doc, ?)";
    let p = || SqlValue::Text(path.clone());
    let op = clause.op.as_str();
    match op {
        "eq" | "ne" | "gt" | "gte" | "lt" | "lte" => {
            let sql_op = match op {
                "eq" => "=",
                "ne" => "<>",
                "gt" => ">",
                "gte" => ">=",
                "lt" => "<",
                _ => "<=",
            };
            if clause.value.is_null() {
                // eq null = field is JSON null or absent;
                // ne null = field present and non-null.
                return Ok(match op {
                    "eq" => (
                        format!("({jtype} IS NULL OR {jtype} = 'null')"),
                        vec![p(), p()],
                    ),
                    "ne" => (
                        format!("({jtype} IS NOT NULL AND {jtype} <> 'null')"),
                        vec![p(), p()],
                    ),
                    _ => return Err(format!("op {op} does not accept null")),
                });
            }
            if clause.value.is_object() || clause.value.is_array() {
                return Err(format!("op {op} needs a scalar value"));
            }
            let guard = type_guard(&clause.value);
            let value = scalar_param(&clause.value)?;
            // eq/ne on numbers/strings: `IS` is type-strict in
            // SQLite (150 IS '150' = 0), so one json_extract
            // replaces the json_type guard + extract pair
            // (slice 26: each call re-parses the document).
            // Bools extract as 1/0 and keep the guarded path.
            if !clause.value.is_boolean() && op == "eq" {
                return Ok((format!("({extract} IS ?)"), vec![p(), value]));
            }
            if !clause.value.is_boolean() && op == "ne" {
                // Absent field extracts NULL; NULL IS x = 0, so
                // NOT(...) counts it as not-equal, as before.
                return Ok((format!("(NOT ({extract} IS ?))"), vec![p(), value]));
            }
            if op == "ne" {
                // Absent field counts as not-equal.
                Ok((
                    format!(
                        "({jtype} IS NULL OR {jtype} {guard} AND {extract} {sql_op} ? \
                             OR {jtype} IS NOT NULL AND NOT ({jtype} {guard}))"
                    ),
                    vec![p(), p(), p(), value, p(), p()],
                ))
            } else if clause.value.is_boolean() {
                Ok((
                    format!("({jtype} {guard} AND {extract} {sql_op} ?)"),
                    vec![p(), p(), value],
                ))
            } else {
                Ok((
                    format!("(typeof({extract}) {guard} AND {extract} {sql_op} ?)"),
                    vec![p(), p(), value],
                ))
            }
        }
        "contains" => {
            if clause.value.is_object() || clause.value.is_array() || clause.value.is_null() {
                return Err("contains needs a scalar value".into());
            }
            let value = scalar_param(&clause.value)?;
            // String substring, or array element membership
            // (type-guarded via typeof on each element).
            Ok((
                format!(
                    "(({jtype} = 'text' AND instr({extract}, ?) > 0) \
                      OR ({jtype} = 'array' AND EXISTS \
                          (SELECT 1 FROM json_each(doc, ?) \
                           WHERE value = ? AND typeof(value) = typeof(?))))"
                ),
                vec![p(), p(), value.clone(), p(), p(), value.clone(), value],
            ))
        }
        "in" => {
            let items = clause.value.as_array().ok_or("in needs an array value")?;
            if items.is_empty() || items.len() > MAX_IN {
                return Err(format!("in needs 1..={MAX_IN} values"));
            }
            let mut params = vec![p()];
            let mut marks = Vec::new();
            for item in items {
                if item.is_object() || item.is_array() || item.is_null() {
                    return Err("in values must be non-null scalars".into());
                }
                marks.push("?");
                params.push(scalar_param(item)?);
            }
            if items[0].is_boolean() {
                // Bools extract as 1/0; keep the json_type guard.
                let guard = type_guard(&items[0]);
                params.insert(0, p());
                return Ok((
                    format!("({jtype} {guard} AND {extract} IN ({}))", marks.join(",")),
                    params,
                ));
            }
            // IN over scalars is type-strict ('150' IN (150) = 0),
            // so no separate type guard is needed.
            Ok((
                format!("({extract} IN ({}))", marks.join(",")),
                params,
            ))
        }
        _ => Err(format!(
            "unknown op: {op} (eq/ne/gt/gte/lt/lte/contains/in)"
        )),
    }
}

fn paging(limit: Option<i64>, offset: Option<i64>) -> Result<(i64, i64), String> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    let offset = offset.unwrap_or(0);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(format!("limit must be 1..={MAX_LIMIT}"));
    }
    if offset < 0 {
        return Err("offset must be >= 0".into());
    }
    Ok((limit, offset))
}

pub(crate) struct QueryOutcome {
    pub documents: Vec<Value>,
    /// (id, updated_at) parallel to `documents` (Console rows).
    pub meta: Vec<(String, i64)>,
    pub count: i64,
}

/// Rows carry `COUNT(*) OVER()` as the 4th column so the total
/// match count comes from the same scan as the page (slice 26:
/// the old count-then-select ran the json_extract/FTS scan
/// twice). `None` count = empty page; caller falls back to a
/// count query only when offset may have skipped past the end.
fn collect_rows(
    rows: impl Iterator<Item = Result<(String, String, i64, i64), rusqlite::Error>>,
) -> Result<(Vec<Value>, Vec<(String, i64)>, Option<i64>), String> {
    let mut documents = Vec::new();
    let mut meta = Vec::new();
    let mut count = None;
    for row in rows {
        let (id, raw, updated_at, total) = row.map_err(|e| e.to_string())?;
        count = Some(total);
        documents.push(serde_json::from_str(&raw).unwrap_or(Value::Null));
        meta.push((id, updated_at));
    }
    Ok((documents, meta, count))
}

/// Run a field query inside a project DB. Shared by the data API
/// and the Console data browser.
pub(crate) fn run_query(
    conn: &Connection,
    collection: &str,
    req: &QueryRequest,
) -> Result<QueryOutcome, String> {
    if req.where_.len() > MAX_WHERE {
        return Err(format!("too many where clauses (max {MAX_WHERE})"));
    }
    if req.order_by.len() > 4 {
        return Err("too many orderBy clauses (max 4)".into());
    }
    let (limit, offset) = paging(req.limit, req.offset)?;
    let mut fragments = vec!["collection = ?".to_string()];
    let mut params: Vec<SqlValue> = vec![SqlValue::Text(collection.to_string())];
    for clause in &req.where_ {
        let (fragment, mut bound) = where_fragment(clause)?;
        fragments.push(fragment);
        params.append(&mut bound);
    }
    let where_sql = fragments.join(" AND ");
    let count_params = params.clone();

    let mut order = String::new();
    let mut order_params: Vec<SqlValue> = Vec::new();
    for clause in &req.order_by {
        let path = json_path(&clause.field)?;
        let dir = match clause.dir.as_deref() {
            None | Some("asc") => "ASC",
            Some("desc") => "DESC",
            Some(other) => return Err(format!("invalid order dir: {other}")),
        };
        // Missing/null fields sort last in both directions.
        order.push_str(&format!("json_extract(doc, ?) {dir} NULLS LAST, "));
        order_params.push(SqlValue::Text(path));
    }
    order.push_str("updated_at, id");
    params.extend(order_params);
    params.push(SqlValue::Integer(limit));
    params.push(SqlValue::Integer(offset));
    let mut stmt = conn
        .prepare(&format!(
            "SELECT id, doc, updated_at, COUNT(*) OVER() FROM documents \
             WHERE {where_sql} ORDER BY {order} LIMIT ? OFFSET ?"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let (documents, meta, count) = collect_rows(rows)?;
    let count = match count {
        Some(n) => n,
        None if offset == 0 => 0,
        None => conn
            .query_row(
                &format!("SELECT COUNT(*) FROM documents WHERE {where_sql}"),
                rusqlite::params_from_iter(count_params.iter()),
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?,
    };
    Ok(QueryOutcome {
        documents,
        meta,
        count,
    })
}

// ---------------------------------------------------------------------------
// Full-text search
// ---------------------------------------------------------------------------

/// Run an FTS search. Terms of >= 3 chars go through the trigram
/// index (ANDed, bm25-ranked); if any term is shorter, the whole
/// query falls back to an instr() substring scan (see module
/// docs). Returns documents + total count.
pub(crate) fn run_search(
    conn: &Connection,
    collection: &str,
    req: &SearchRequest,
) -> Result<QueryOutcome, String> {
    let (limit, offset) = paging(req.limit, req.offset)?;
    let terms: Vec<&str> = req.q.split_whitespace().collect();
    if terms.is_empty() {
        return Err("q must not be empty".into());
    }
    if terms.len() > 16 {
        return Err("too many search terms (max 16)".into());
    }
    let use_fts = terms.iter().all(|t| t.chars().count() >= 3);
    let (where_sql, mut params): (String, Vec<SqlValue>) = if use_fts {
        // Quote each term as an FTS5 phrase; doubling embedded
        // quotes is the FTS5 escaping rule, and the whole MATCH
        // string is a bound parameter besides.
        let match_expr = terms
            .iter()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" ");
        (
            "f.collection = ? AND documents_fts MATCH ?".to_string(),
            vec![
                SqlValue::Text(collection.to_string()),
                SqlValue::Text(match_expr),
            ],
        )
    } else {
        let mut fragments = vec!["f.collection = ?".to_string()];
        let mut bound = vec![SqlValue::Text(collection.to_string())];
        for term in &terms {
            fragments.push("instr(lower(f.text), lower(?)) > 0".to_string());
            bound.push(SqlValue::Text(term.to_string()));
        }
        (fragments.join(" AND "), bound)
    };
    // Count on the FTS table alone (no JOIN): every FTS row has
    // a documents row by construction (index sync on write).
    let count: i64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM documents_fts f WHERE {where_sql}"),
            rusqlite::params_from_iter(params.iter()),
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    params.push(SqlValue::Integer(limit));
    params.push(SqlValue::Integer(offset));
    // bm25() cannot combine with window functions, so search
    // keeps count+select; the FTS branch ranks/limits rowids in
    // a subquery first and only then joins documents for the
    // page, instead of joining every match.
    let sql = if use_fts {
        format!(
            "SELECT d.id, d.doc, d.updated_at, 0 FROM (\
                SELECT f.rowid AS rid, bm25(documents_fts) AS rank \
                FROM documents_fts f WHERE {where_sql} \
                ORDER BY rank, f.doc_id LIMIT ? OFFSET ?) s \
             JOIN documents d ON d.rowid = s.rid ORDER BY s.rank, d.id"
        )
    } else {
        format!(
            "SELECT d.id, d.doc, d.updated_at, 0 \
             FROM documents_fts f JOIN documents d ON d.rowid = f.rowid \
             WHERE {where_sql} ORDER BY d.updated_at DESC, d.id LIMIT ? OFFSET ?"
        )
    };
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let (documents, meta, _) = collect_rows(rows)?;
    Ok(QueryOutcome {
        documents,
        meta,
        count,
    })
}

// ---------------------------------------------------------------------------
// HTTP handlers (behind data_auth: data.collections permission)
// ---------------------------------------------------------------------------

pub(crate) async fn docs_query(
    State(state): State<AppState>,
    Path((project, collection)): Path<(String, String)>,
    Json(req): Json<QueryRequest>,
) -> ApiResult<Json<Value>> {
    check_collection(&collection)?;
    let (limit, offset) =
        paging(req.limit, req.offset).map_err(|e| err(StatusCode::BAD_REQUEST, &e))?;
    let outcome = state
        .with_db(&project, |conn| run_query(conn, &collection, &req))
        .map_err(|(status, body)| {
            // Validation errors from run_query are client errors,
            // not 500s; with_db wraps closure errors as 500.
            let msg = body.0.error.clone();
            if status == StatusCode::INTERNAL_SERVER_ERROR
                && (msg.contains("invalid")
                    || msg.contains("unknown op")
                    || msg.contains("needs")
                    || msg.contains("must")
                    || msg.contains("too many")
                    || msg.contains("does not accept"))
            {
                err(StatusCode::BAD_REQUEST, &msg)
            } else {
                (status, body)
            }
        })?;
    Ok(Json(json!({
        "project": project,
        "collection": collection,
        "documents": outcome.documents,
        "count": outcome.count,
        "limit": limit,
        "offset": offset,
    })))
}

pub(crate) async fn docs_search(
    State(state): State<AppState>,
    Path((project, collection)): Path<(String, String)>,
    Json(req): Json<SearchRequest>,
) -> ApiResult<Json<Value>> {
    check_collection(&collection)?;
    let (limit, offset) =
        paging(req.limit, req.offset).map_err(|e| err(StatusCode::BAD_REQUEST, &e))?;
    if req.q.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "q must not be empty"));
    }
    let outcome = state.with_db(&project, |conn| run_search(conn, &collection, &req))?;
    Ok(Json(json!({
        "project": project,
        "collection": collection,
        "documents": outcome.documents,
        "count": outcome.count,
        "limit": limit,
        "offset": offset,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE documents (
                collection TEXT NOT NULL, id TEXT NOT NULL,
                doc TEXT NOT NULL,
                updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
                PRIMARY KEY (collection, id));",
        )
        .unwrap();
        ensure_schema(&conn).unwrap();
        let docs = [
            (
                "a",
                json!({"id":"a","name":"张三","amount":150,"status":"已成交",
                          "addr":{"city":"上海"},"tags":["vip","老客户"]}),
            ),
            (
                "b",
                json!({"id":"b","name":"李四","amount":80,"status":"潜在",
                          "addr":{"city":"北京"},"tags":["新客户"]}),
            ),
            (
                "c",
                json!({"id":"c","name":"Alice","amount":200,"status":"已成交",
                          "note":"customer management system"}),
            ),
            ("d", json!({"id":"d","name":"王五","status":"潜在"})),
        ];
        for (id, doc) in docs {
            conn.execute(
                "INSERT INTO documents (collection, id, doc) VALUES ('customers', ?1, ?2)",
                rusqlite::params![id, doc.to_string()],
            )
            .unwrap();
            let rowid = conn.last_insert_rowid();
            index_upsert(&conn, rowid, "customers", id, &doc).unwrap();
        }
        conn
    }

    fn ids(outcome: &QueryOutcome) -> Vec<String> {
        outcome
            .documents
            .iter()
            .map(|d| d["id"].as_str().unwrap().to_string())
            .collect()
    }

    fn query(conn: &Connection, body: Value) -> QueryOutcome {
        let req: QueryRequest = serde_json::from_value(body).unwrap();
        run_query(conn, "customers", &req).unwrap()
    }

    #[test]
    fn operators_and_nesting() {
        let conn = seed();
        assert_eq!(
            ids(&query(
                &conn,
                json!({"where":[{"field":"status","op":"eq","value":"已成交"}]})
            )),
            ["a", "c"]
        );
        assert_eq!(
            ids(&query(
                &conn,
                json!({"where":[{"field":"amount","op":"gte","value":150}]})
            )),
            ["a", "c"]
        );
        assert_eq!(
            ids(&query(
                &conn,
                json!({"where":[{"field":"amount","op":"lt","value":100}]})
            )),
            ["b"]
        );
        // Nested path.
        assert_eq!(
            ids(&query(
                &conn,
                json!({"where":[{"field":"addr.city","op":"eq","value":"上海"}]})
            )),
            ["a"]
        );
        // ne includes documents missing the field.
        assert_eq!(
            ids(&query(
                &conn,
                json!({"where":[{"field":"addr.city","op":"ne","value":"上海"}]})
            )),
            ["b", "c", "d"]
        );
        // Type guard: string "150" must not match numeric 150.
        assert_eq!(
            query(
                &conn,
                json!({"where":[{"field":"amount","op":"eq","value":"150"}]})
            )
            .count,
            0
        );
        // contains: substring and array membership.
        assert_eq!(
            ids(&query(
                &conn,
                json!({"where":[{"field":"name","op":"contains","value":"张"}]})
            )),
            ["a"]
        );
        assert_eq!(
            ids(&query(
                &conn,
                json!({"where":[{"field":"tags","op":"contains","value":"vip"}]})
            )),
            ["a"]
        );
        // in.
        assert_eq!(
            ids(&query(
                &conn,
                json!({"where":[{"field":"status","op":"in","value":["潜在","流失"]}]})
            )),
            ["b", "d"]
        );
        // AND combination + count before paging.
        let out = query(
            &conn,
            json!({"where":[{"field":"status","op":"eq","value":"已成交"},
                            {"field":"amount","op":"gt","value":100}],
                   "limit":1}),
        );
        assert_eq!(out.count, 2);
        assert_eq!(out.documents.len(), 1);
    }

    #[test]
    fn order_and_paging() {
        let conn = seed();
        let out = query(&conn, json!({"orderBy":[{"field":"amount","dir":"desc"}]}));
        // Missing amount sorts last even descending.
        assert_eq!(ids(&out), ["c", "a", "b", "d"]);
        let page = query(
            &conn,
            json!({"orderBy":[{"field":"amount","dir":"asc"}],"limit":2,"offset":1}),
        );
        assert_eq!(ids(&page), ["a", "c"]);
        assert_eq!(page.count, 4);
    }

    #[test]
    fn injection_attempts_are_rejected_or_bound() {
        let conn = seed();
        // Field path breakout attempts -> validation error.
        for field in ["name\" OR 1=1 --", "$.name", "a b", "a[0]", ""] {
            let req: QueryRequest =
                serde_json::from_value(json!({"where":[{"field":field,"op":"eq","value":"x"}]}))
                    .unwrap();
            assert!(
                run_query(&conn, "customers", &req).is_err(),
                "field {field}"
            );
        }
        // Value injection is bound: matches nothing, table intact.
        let out = query(
            &conn,
            json!({"where":[{"field":"name","op":"eq","value":"' OR '1'='1"}]}),
        );
        assert_eq!(out.count, 0);
        let out = query(
            &conn,
            json!({"where":[{"field":"name","op":"contains","value":"%'; DROP TABLE documents;--"}]}),
        );
        assert_eq!(out.count, 0);
        assert_eq!(query(&conn, json!({})).count, 4);
        // Unknown op / bad dir rejected.
        let req: QueryRequest =
            serde_json::from_value(json!({"where":[{"field":"name","op":"like","value":"x"}]}))
                .unwrap();
        assert!(run_query(&conn, "customers", &req).is_err());
    }

    #[test]
    fn fts_chinese_english_and_short_terms() {
        let conn = seed();
        let search = |q: &str| {
            run_search(
                &conn,
                "customers",
                &SearchRequest {
                    q: q.into(),
                    limit: None,
                    offset: None,
                },
            )
            .unwrap()
        };
        // Trigram substring over Chinese (>= 3 chars).
        assert_eq!(ids(&search("老客户")), ["a"]);
        // Partial Latin word via trigram.
        assert_eq!(ids(&search("custom")), ["c"]);
        // Multi-term AND.
        assert_eq!(ids(&search("customer management")), ["c"]);
        assert_eq!(search("customer 上海").count, 0);
        // 2-char Chinese falls back to instr scan.
        assert_eq!(ids(&search("成交")), ["a", "c"]);
        // FTS syntax in the query is treated as literal text.
        assert_eq!(search("\" OR \"").count, 0);
    }

    #[test]
    fn index_sync_and_backfill() {
        let conn = seed();
        // Simulate a pre-FTS database: drop index rows, reopen.
        conn.execute("DELETE FROM documents_fts", []).unwrap();
        ensure_schema(&conn).unwrap();
        let out = run_search(
            &conn,
            "customers",
            &SearchRequest {
                q: "老客户".into(),
                limit: None,
                offset: None,
            },
        )
        .unwrap();
        assert_eq!(ids(&out), ["a"]);
        // Update: old text gone, new text found.
        let rowid: i64 = conn
            .query_row("SELECT rowid FROM documents WHERE id='a'", [], |r| r.get(0))
            .unwrap();
        let doc = json!({"id":"a","name":"张三","note":"全新备注内容"});
        conn.execute(
            "UPDATE documents SET doc=?1 WHERE id='a'",
            [doc.to_string()],
        )
        .unwrap();
        index_upsert(&conn, rowid, "customers", "a", &doc).unwrap();
        let search = |q: &str| {
            run_search(
                &conn,
                "customers",
                &SearchRequest {
                    q: q.into(),
                    limit: None,
                    offset: None,
                },
            )
            .unwrap()
            .count
        };
        assert_eq!(search("老客户"), 0);
        assert_eq!(search("全新备注"), 1);
        // Delete removes from index.
        index_remove(&conn, rowid).unwrap();
        assert_eq!(search("全新备注"), 0);
    }
}
