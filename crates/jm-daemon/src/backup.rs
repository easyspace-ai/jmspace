//! Project backups: single-file snapshot packages (`.jmbak`).
//!
//! A package is a zip container holding `manifest.json`
//! (format/version/project/created_at/reason/label + per-entry
//! size and SHA-256), `project.db` (SQLite online snapshot via
//! `VACUUM INTO`, consistent while the daemon keeps serving) and
//! `files/<id>` for every file row in the project database.
//! Packages live under `<data-dir>/backups/<project>/` and are the
//! export/import unit: download one, upload it to another daemon.
//!
//! Restore is verify-first: zip structure, entry paths, sizes and
//! checksums, manifest/project match and SQLite integrity are all
//! checked before anything on disk changes; then a `pre-restore`
//! snapshot of the current state is taken, and the database +
//! files directory are swapped in under the per-project connection
//! lock with rename-based rollback on failure.
//!
//! Access: master token (`/api/backups/...`), Console session
//! (`/api/console/backups/...`), or an app token whose manifest
//! declares the `data.backup` permission on its own project
//! (`/api/projects/<p>/backups/...`); when the project has
//! `require_auth` on, app-token restore/delete additionally need
//! an admin end-user session.
//!
//! Scheduled backups: per-project interval + keep count stored in
//! system.db, driven by a daemon loop; rotation only prunes
//! `scheduled` snapshots, manual/imported/pre-restore ones stay.

use crate::{AppState, auth, err, random_hex, sha256_hex, unix_millis};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use jm_contracts::{ApiError, valid_project_id};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path as FsPath, PathBuf};

type ApiResult<T> = Result<T, (StatusCode, Json<ApiError>)>;

const FORMAT: &str = "jmspace-backup";
const FORMAT_VERSION: u64 = 1;
/// Imported packages are held in memory; cap them well above any
/// realistic local project while refusing absurd uploads.
pub(crate) const MAX_PACKAGE_BYTES: usize = 512 * 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;

fn now_secs() -> i64 {
    (unix_millis() / 1000) as i64
}

fn backups_dir(state: &AppState, project: &str) -> PathBuf {
    state.data_dir.join("backups").join(project)
}

fn valid_backup_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn new_backup_id() -> String {
    format!("{}-{}", unix_millis(), random_hex(4))
}

fn check_project(project: &str) -> ApiResult<()> {
    if valid_project_id(project) {
        Ok(())
    } else {
        Err(err(StatusCode::BAD_REQUEST, "invalid project id"))
    }
}

// ---------------------------------------------------------------------------
// Zip container (write: deflate; read: stored + deflate, central dir)
// ---------------------------------------------------------------------------

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *slot = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

fn zip_write(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        let _ = encoder.write_all(data);
        let compressed = encoder.finish().unwrap_or_default();
        // Stored when deflate does not help (already-compressed files).
        let (method, payload): (u16, &[u8]) = if compressed.len() < data.len() {
            (8, &compressed)
        } else {
            (0, data)
        };
        let name_bytes = name.as_bytes();
        let mut local = Vec::with_capacity(30 + name_bytes.len());
        local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        local.extend_from_slice(&20u16.to_le_bytes()); // version needed
        local.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
        local.extend_from_slice(&method.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes()); // mod time
        local.extend_from_slice(&0x21u16.to_le_bytes()); // mod date 1980-01-01
        local.extend_from_slice(&crc.to_le_bytes());
        local.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        local.extend_from_slice(&(data.len() as u32).to_le_bytes());
        local.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes()); // extra len
        local.extend_from_slice(name_bytes);
        out.extend_from_slice(&local);
        out.extend_from_slice(payload);

        let mut cen = Vec::with_capacity(46 + name_bytes.len());
        cen.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cen.extend_from_slice(&20u16.to_le_bytes()); // version made by
        cen.extend_from_slice(&20u16.to_le_bytes()); // version needed
        cen.extend_from_slice(&0x0800u16.to_le_bytes());
        cen.extend_from_slice(&method.to_le_bytes());
        cen.extend_from_slice(&0u16.to_le_bytes());
        cen.extend_from_slice(&0x21u16.to_le_bytes());
        cen.extend_from_slice(&crc.to_le_bytes());
        cen.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cen.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cen.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cen.extend_from_slice(&[0u8; 12]); // extra/comment/disk/attrs
        cen.extend_from_slice(&offset.to_le_bytes());
        cen.extend_from_slice(name_bytes);
        central.extend_from_slice(&cen);
    }
    let central_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn read_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(at)?, *b.get(at + 1)?]))
}
fn read_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes([
        *b.get(at)?,
        *b.get(at + 1)?,
        *b.get(at + 2)?,
        *b.get(at + 3)?,
    ]))
}

/// Entry names a backup package may contain. Anything else
/// (absolute paths, `..`, nested dirs) is rejected outright.
fn safe_entry_name(name: &str) -> bool {
    if name == "manifest.json" || name == "project.db" {
        return true;
    }
    match name.strip_prefix("files/") {
        Some(rest) => {
            !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
                && !rest.starts_with('.')
        }
        None => false,
    }
}

fn zip_read(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    if bytes.len() > MAX_PACKAGE_BYTES {
        return Err("备份包过大".into());
    }
    // End-of-central-directory record sits in the last 64KiB+22.
    let window_start = bytes.len().saturating_sub(65_557);
    let eocd = (window_start..bytes.len().saturating_sub(21))
        .rev()
        .find(|&i| read_u32(bytes, i) == Some(0x0605_4b50))
        .ok_or("不是合法的备份包（zip 目录缺失）")?;
    let count = read_u16(bytes, eocd + 10).ok_or("备份包目录损坏")? as usize;
    if count > MAX_ENTRIES {
        return Err("备份包条目过多".into());
    }
    let mut at = read_u32(bytes, eocd + 16).ok_or("备份包目录损坏")? as usize;
    let mut entries = Vec::with_capacity(count);
    let mut total_raw: u64 = 0;
    for _ in 0..count {
        if read_u32(bytes, at) != Some(0x0201_4b50) {
            return Err("备份包目录损坏".into());
        }
        let method = read_u16(bytes, at + 10).ok_or("备份包目录损坏")?;
        let comp_size = read_u32(bytes, at + 20).ok_or("备份包目录损坏")? as usize;
        let raw_size = read_u32(bytes, at + 24).ok_or("备份包目录损坏")? as u64;
        let name_len = read_u16(bytes, at + 28).ok_or("备份包目录损坏")? as usize;
        let extra_len = read_u16(bytes, at + 30).ok_or("备份包目录损坏")? as usize;
        let comment_len = read_u16(bytes, at + 32).ok_or("备份包目录损坏")? as usize;
        let local_at = read_u32(bytes, at + 42).ok_or("备份包目录损坏")? as usize;
        let name = std::str::from_utf8(
            bytes
                .get(at + 46..at + 46 + name_len)
                .ok_or("备份包目录损坏")?,
        )
        .map_err(|_| "备份包条目名不是 UTF-8")?
        .to_string();
        if !safe_entry_name(&name) {
            return Err(format!("备份包条目路径不安全：{name}"));
        }
        total_raw += raw_size;
        if total_raw > MAX_PACKAGE_BYTES as u64 {
            return Err("备份包解压后过大".into());
        }
        if read_u32(bytes, local_at) != Some(0x0403_4b50) {
            return Err("备份包条目损坏".into());
        }
        let lname = read_u16(bytes, local_at + 26).ok_or("备份包条目损坏")? as usize;
        let lextra = read_u16(bytes, local_at + 28).ok_or("备份包条目损坏")? as usize;
        let data_at = local_at + 30 + lname + lextra;
        let comp = bytes
            .get(data_at..data_at + comp_size)
            .ok_or("备份包条目损坏")?;
        let data = match method {
            0 => comp.to_vec(),
            8 => {
                let mut buf = Vec::with_capacity(raw_size as usize);
                flate2::read::DeflateDecoder::new(comp)
                    .take(raw_size + 1)
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("备份包解压失败：{e}"))?;
                buf
            }
            other => return Err(format!("备份包压缩方式不支持（method {other}）")),
        };
        if data.len() as u64 != raw_size {
            return Err("备份包条目大小不一致".into());
        }
        entries.push((name, data));
        at += 46 + name_len + extra_len + comment_len;
    }
    Ok(entries)
}

// ---------------------------------------------------------------------------
// Package build / verify
// ---------------------------------------------------------------------------

struct Package {
    manifest: Value,
    entries: HashMap<String, Vec<u8>>,
}

fn build_package(
    project: &str,
    reason: &str,
    label: &str,
    db_bytes: Vec<u8>,
    files: Vec<(String, Vec<u8>)>,
) -> Vec<u8> {
    let mut payload: Vec<(String, Vec<u8>)> = vec![("project.db".to_string(), db_bytes)];
    for (id, bytes) in files {
        payload.push((format!("files/{id}"), bytes));
    }
    let entry_meta: Vec<Value> = payload
        .iter()
        .map(|(path, data)| {
            json!({
                "path": path,
                "size": data.len(),
                "sha256": sha256_hex(data),
            })
        })
        .collect();
    let manifest = json!({
        "format": FORMAT,
        "version": FORMAT_VERSION,
        "project": project,
        "created_at": now_secs(),
        "reason": reason,
        "label": label,
        "entries": entry_meta,
    });
    let mut entries = vec![(
        "manifest.json".to_string(),
        serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
    )];
    entries.extend(payload);
    zip_write(&entries)
}

/// Full verification: structure, manifest, per-entry size+SHA-256,
/// exact entry-set match. Returns the parsed package; callers
/// still check `manifest.project` and DB integrity before use.
fn verify_package(bytes: &[u8]) -> Result<Package, String> {
    let raw = zip_read(bytes)?;
    let mut entries: HashMap<String, Vec<u8>> = HashMap::new();
    for (name, data) in raw {
        if entries.insert(name.clone(), data).is_some() {
            return Err(format!("备份包条目重复：{name}"));
        }
    }
    let manifest_bytes = entries
        .get("manifest.json")
        .ok_or("备份包缺 manifest.json")?;
    let manifest: Value =
        serde_json::from_slice(manifest_bytes).map_err(|_| "备份包 manifest 不是合法 JSON")?;
    if manifest["format"] != FORMAT {
        return Err("不是 jmspace 备份包".into());
    }
    if manifest["version"].as_u64() != Some(FORMAT_VERSION) {
        return Err(format!("备份包版本不支持：{}", manifest["version"]));
    }
    let listed = manifest["entries"]
        .as_array()
        .ok_or("备份包 manifest 缺 entries")?;
    if listed.len() + 1 != entries.len() {
        return Err("备份包条目与清单不一致".into());
    }
    let mut seen_db = false;
    for item in listed {
        let path = item["path"].as_str().ok_or("清单条目缺 path")?;
        let data = entries
            .get(path)
            .ok_or_else(|| format!("备份包缺条目：{path}"))?;
        if item["size"].as_u64() != Some(data.len() as u64) {
            return Err(format!("备份包条目大小校验失败：{path}"));
        }
        if item["sha256"].as_str() != Some(sha256_hex(data).as_str()) {
            return Err(format!("备份包条目校验和失败：{path}（包已损坏）"));
        }
        if path == "project.db" {
            seen_db = true;
        }
    }
    if !seen_db {
        return Err("备份包缺 project.db".into());
    }
    Ok(Package { manifest, entries })
}

fn check_db_integrity(db_bytes: &[u8], staging: &FsPath) -> Result<(), String> {
    std::fs::write(staging, db_bytes).map_err(|e| e.to_string())?;
    let result = (|| {
        let conn = rusqlite::Connection::open(staging).map_err(|e| e.to_string())?;
        let verdict: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if verdict != "ok" {
            return Err(format!("备份数据库完整性检查失败：{verdict}"));
        }
        for table in ["kv", "documents", "files"] {
            let found: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            if found == 0 {
                return Err(format!("备份数据库缺表：{table}"));
            }
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(staging);
    result
}

fn info_json(project: &str, id: &str, manifest: &Value, package_size: u64) -> Value {
    let file_count = manifest["entries"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|e| e["path"].as_str().is_some_and(|p| p.starts_with("files/")))
                .count()
        })
        .unwrap_or(0);
    let db_bytes = manifest["entries"]
        .as_array()
        .and_then(|a| {
            a.iter()
                .find(|e| e["path"] == "project.db")
                .and_then(|e| e["size"].as_u64())
        })
        .unwrap_or(0);
    json!({
        "id": id,
        "project": project,
        "filename": format!("{project}-{id}.jmbak"),
        "reason": manifest["reason"].as_str().unwrap_or("manual"),
        "label": manifest["label"].as_str().unwrap_or(""),
        "created_at": manifest["created_at"].as_i64().unwrap_or(0),
        "size": package_size,
        "db_bytes": db_bytes,
        "file_count": file_count,
    })
}

fn list_backups(state: &AppState, project: &str) -> Vec<Value> {
    let dir = backups_dir(state, project);
    let mut out = Vec::new();
    if let Ok(read) = std::fs::read_dir(&dir) {
        for entry in read.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(id) = name.strip_suffix(".jmbak") else {
                continue;
            };
            if !valid_backup_id(id) {
                continue;
            }
            // List from the manifest only; a package whose manifest
            // cannot be read is surfaced as corrupt, not hidden.
            match std::fs::read(&path).ok().and_then(|b| {
                let size = b.len() as u64;
                verify_package(&b).ok().map(|p| (p.manifest, size))
            }) {
                Some((manifest, size)) => out.push(info_json(project, id, &manifest, size)),
                None => out.push(json!({
                    "id": id, "project": project,
                    "filename": format!("{project}-{id}.jmbak"),
                    "reason": "corrupt", "label": "包损坏，无法恢复",
                    "created_at": 0, "size": entry.metadata().map(|m| m.len()).unwrap_or(0),
                    "db_bytes": 0, "file_count": 0, "corrupt": true,
                })),
            }
        }
    }
    out.sort_by(|a, b| {
        b["created_at"]
            .as_i64()
            .cmp(&a["created_at"].as_i64())
            .then_with(|| b["id"].as_str().cmp(&a["id"].as_str()))
    });
    out
}

/// Snapshot the live project: `VACUUM INTO` under the connection
/// lock gives a consistent DB image; file payloads are then read
/// for exactly the ids the snapshot references.
fn create_snapshot(
    state: &AppState,
    project: &str,
    reason: &str,
    label: &str,
) -> Result<Value, String> {
    let dir = backups_dir(state, project);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let id = new_backup_id();
    let staging_db = dir.join(format!(".staging-{id}.db"));
    let file_ids: Vec<String> = state
        .with_db(project, |conn| {
            let target = staging_db.to_string_lossy().replace('\'', "''");
            conn.execute_batch(&format!("VACUUM INTO '{target}'"))
                .map_err(|e| e.to_string())?;
            let mut stmt = conn
                .prepare("SELECT id FROM files ORDER BY id")
                .map_err(|e| e.to_string())?;
            let ids = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            Ok(ids)
        })
        .map_err(|(_, e)| e.0.error)?;
    let db_bytes = std::fs::read(&staging_db).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&staging_db);
    let files_dir = state
        .data_dir
        .join("projects")
        .join(format!("{project}-files"));
    let mut files = Vec::new();
    for fid in &file_ids {
        // File ids are daemon-generated; still refuse anything that
        // could escape the files directory.
        if !safe_entry_name(&format!("files/{fid}")) {
            continue;
        }
        if let Ok(bytes) = std::fs::read(files_dir.join(fid)) {
            files.push((fid.clone(), bytes));
        }
    }
    let package = build_package(project, reason, label, db_bytes, files);
    let tmp = dir.join(format!(".tmp-{id}.jmbak"));
    std::fs::write(&tmp, &package).map_err(|e| e.to_string())?;
    let dest = dir.join(format!("{id}.jmbak"));
    std::fs::rename(&tmp, &dest).map_err(|e| e.to_string())?;
    let manifest = verify_package(&package)
        .map(|p| p.manifest)
        .unwrap_or_else(|_| json!({}));
    Ok(info_json(project, &id, &manifest, package.len() as u64))
}

/// Create a snapshot and return its package bytes too (WebDAV
/// sync uploads exactly this package; the local copy stays in
/// the backups dir like any other snapshot).
pub(crate) fn snapshot_package(
    state: &AppState,
    project: &str,
    reason: &str,
    label: &str,
) -> Result<(Value, Vec<u8>), String> {
    let info = create_snapshot(state, project, reason, label)?;
    let id = info["id"].as_str().unwrap_or_default().to_string();
    let bytes = std::fs::read(backups_dir(state, project).join(format!("{id}.jmbak")))
        .map_err(|e| e.to_string())?;
    Ok((info, bytes))
}

/// Import a downloaded package (WebDAV pull): verify-first, same
/// path as the HTTP import endpoint.
pub(crate) fn import_bytes(state: &AppState, project: &str, bytes: &[u8]) -> Result<Value, String> {
    import_package(state, project, bytes)
}

fn rotate_scheduled(state: &AppState, project: &str, keep: usize) {
    let scheduled: Vec<Value> = list_backups(state, project)
        .into_iter()
        .filter(|b| b["reason"] == "scheduled")
        .collect();
    for old in scheduled.iter().skip(keep) {
        if let Some(id) = old["id"].as_str() {
            let _ = std::fs::remove_file(backups_dir(state, project).join(format!("{id}.jmbak")));
        }
    }
}

/// Restore a verified package. The current state is snapshotted
/// first (`pre-restore`), then DB + files are swapped under the
/// connection lock; any failure mid-swap renames the originals
/// back before returning.
fn restore_package(state: &AppState, project: &str, id: &str) -> Result<Value, String> {
    if !valid_backup_id(id) {
        return Err("invalid backup id".into());
    }
    let path = backups_dir(state, project).join(format!("{id}.jmbak"));
    let bytes = std::fs::read(&path).map_err(|_| "备份不存在".to_string())?;
    let package = verify_package(&bytes)?;
    if package.manifest["project"].as_str() != Some(project) {
        return Err(format!(
            "备份包属于 project {}，不能恢复到 {project}",
            package.manifest["project"].as_str().unwrap_or("?")
        ));
    }
    let projects_dir = state.data_dir.join("projects");
    std::fs::create_dir_all(&projects_dir).map_err(|e| e.to_string())?;
    let stamp = new_backup_id();
    check_db_integrity(
        &package.entries["project.db"],
        &projects_dir.join(format!(".verify-{stamp}.db")),
    )?;

    // Safety net first: current state stays recoverable whatever
    // happens below.
    let pre = create_snapshot(
        state,
        project,
        "pre-restore",
        &format!("恢复 {id} 前自动留底"),
    )?;

    // Stage the incoming files directory beside the live one.
    let files_dir = projects_dir.join(format!("{project}-files"));
    let staged_files = projects_dir.join(format!(".{project}-files-staged-{stamp}"));
    std::fs::create_dir_all(&staged_files).map_err(|e| e.to_string())?;
    for (name, data) in &package.entries {
        if let Some(fid) = name.strip_prefix("files/") {
            std::fs::write(staged_files.join(fid), data).map_err(|e| e.to_string())?;
        }
    }
    let staged_db = projects_dir.join(format!(".{project}-staged-{stamp}.db"));
    std::fs::write(&staged_db, &package.entries["project.db"]).map_err(|e| e.to_string())?;

    let live_db = projects_dir.join(format!("{project}.db"));
    let stash_db = projects_dir.join(format!(".{project}-stash-{stamp}.db"));
    let stash_files = projects_dir.join(format!(".{project}-files-stash-{stamp}"));

    // Hold the connection lock across the swap so no request can
    // observe a half-restored project; drop the cached connection
    // so the next request reopens the restored file.
    let dbs = state.evict_db(project);
    let swap = (|| -> Result<(), String> {
        if live_db.exists() {
            std::fs::rename(&live_db, &stash_db).map_err(|e| e.to_string())?;
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            let side = projects_dir.join(format!("{project}.db{suffix}"));
            if side.exists() {
                let _ = std::fs::remove_file(&side);
            }
        }
        std::fs::rename(&staged_db, &live_db).map_err(|e| e.to_string())?;
        if files_dir.exists() {
            std::fs::rename(&files_dir, &stash_files).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&staged_files, &files_dir).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if let Err(e) = swap {
        // Roll back: originals return, staged pieces are dropped.
        let _ = std::fs::remove_file(&live_db);
        if stash_db.exists() {
            let _ = std::fs::rename(&stash_db, &live_db);
        }
        if files_dir.exists() && stash_files.exists() {
            let _ = std::fs::remove_dir_all(&files_dir);
        }
        if stash_files.exists() {
            let _ = std::fs::rename(&stash_files, &files_dir);
        }
        let _ = std::fs::remove_file(&staged_db);
        let _ = std::fs::remove_dir_all(&staged_files);
        return Err(format!("恢复失败，已回滚到恢复前状态：{e}"));
    }
    drop(dbs);
    let _ = std::fs::remove_file(&stash_db);
    let _ = std::fs::remove_dir_all(&stash_files);
    Ok(json!({
        "restored": id,
        "project": project,
        "pre_restore_backup": pre["id"],
    }))
}

fn import_package(state: &AppState, project: &str, bytes: &[u8]) -> Result<Value, String> {
    let package = verify_package(bytes)?;
    if package.manifest["project"].as_str() != Some(project) {
        return Err(format!(
            "备份包属于 project {}，不能导入到 {project}",
            package.manifest["project"].as_str().unwrap_or("?")
        ));
    }
    let dir = backups_dir(state, project);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    check_db_integrity(
        &package.entries["project.db"],
        &dir.join(format!(".verify-{}.db", new_backup_id())),
    )?;
    // Repackage with reason=import so list/rotation semantics are
    // ours, payloads byte-identical.
    let files: Vec<(String, Vec<u8>)> = package
        .entries
        .iter()
        .filter_map(|(name, data)| {
            name.strip_prefix("files/")
                .map(|fid| (fid.to_string(), data.clone()))
        })
        .collect();
    let label = package.manifest["label"].as_str().unwrap_or("").to_string();
    let rebuilt = build_package(
        project,
        "import",
        &label,
        package.entries["project.db"].clone(),
        files,
    );
    let id = new_backup_id();
    let tmp = dir.join(format!(".tmp-{id}.jmbak"));
    std::fs::write(&tmp, &rebuilt).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, dir.join(format!("{id}.jmbak"))).map_err(|e| e.to_string())?;
    let manifest = verify_package(&rebuilt)
        .map(|p| p.manifest)
        .unwrap_or_else(|_| json!({}));
    Ok(info_json(project, &id, &manifest, rebuilt.len() as u64))
}

// ---------------------------------------------------------------------------
// Scheduled backups
// ---------------------------------------------------------------------------

fn ensure_schedule_table(state: &AppState) {
    let db = state.system_db.lock().expect("system db");
    let _ = db.execute_batch(
        "CREATE TABLE IF NOT EXISTS backup_schedules (
            project TEXT PRIMARY KEY,
            enabled INTEGER NOT NULL DEFAULT 0,
            interval_secs INTEGER NOT NULL DEFAULT 86400,
            keep INTEGER NOT NULL DEFAULT 7,
            last_run_at INTEGER NOT NULL DEFAULT 0
        );",
    );
}

fn schedule_json(state: &AppState, project: &str) -> Value {
    ensure_schedule_table(state);
    let db = state.system_db.lock().expect("system db");
    let row = db
        .query_row(
            "SELECT enabled, interval_secs, keep, last_run_at FROM backup_schedules WHERE project=?1",
            [project],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            },
        )
        .ok();
    match row {
        Some((enabled, interval, keep, last)) => json!({
            "project": project, "enabled": enabled != 0,
            "interval_secs": interval, "keep": keep, "last_run_at": last,
        }),
        None => json!({
            "project": project, "enabled": false,
            "interval_secs": 86400, "keep": 7, "last_run_at": 0,
        }),
    }
}

/// Daemon loop: due schedules snapshot + rotate. First run after
/// enabling happens one interval later unless never run (last=0),
/// in which case it runs immediately so enabling is verifiable.
pub(crate) async fn scheduler_loop(state: AppState) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        ensure_schedule_table(&state);
        let due: Vec<(String, i64)> = {
            let db = state.system_db.lock().expect("system db");
            let mut stmt = match db.prepare(
                "SELECT project, keep FROM backup_schedules
                 WHERE enabled=1 AND (?1 - last_run_at) >= interval_secs",
            ) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let rows = stmt.query_map([now_secs()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            });
            match rows {
                Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
                Err(_) => Vec::new(),
            }
        };
        for (project, keep) in due {
            if !valid_project_id(&project) {
                continue;
            }
            // Claim the slot first so a slow snapshot cannot double-run.
            {
                let db = state.system_db.lock().expect("system db");
                let _ = db.execute(
                    "UPDATE backup_schedules SET last_run_at=?1 WHERE project=?2",
                    rusqlite::params![now_secs(), project],
                );
            }
            let st = state.clone();
            let proj = project.clone();
            let _ = tokio::task::spawn_blocking(move || {
                match create_snapshot(&st, &proj, "scheduled", "定时备份") {
                    Ok(info) => {
                        crate::logs::emit(
                            &st,
                            "info",
                            "backup",
                            Some(&proj),
                            "定时备份完成",
                            json!({ "backup": info }),
                        );
                        rotate_scheduled(&st, &proj, keep.max(1) as usize)
                    }
                    Err(e) => {
                        eprintln!("scheduled backup {proj} failed: {e}");
                        crate::logs::emit(
                            &st,
                            "error",
                            "backup",
                            Some(&proj),
                            format!("定时备份失败：{e}"),
                            json!({}),
                        );
                    }
                }
            })
            .await;
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP handlers (shared by master / console / app-token surfaces)
// ---------------------------------------------------------------------------

/// App-token restore/delete on a require_auth project needs an
/// admin end-user; master/console callers have no user session
/// and are already fully privileged, so only enforce when a
/// session is present-but-not-admin or auth is required and the
/// caller is not master. The router layer already authenticated
/// the token; here we distinguish by master-token header.
fn guard_destructive(state: &AppState, project: &str, headers: &HeaderMap) -> ApiResult<()> {
    if !state.auth.enabled || !auth::require_auth(state, project) {
        return Ok(());
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default();
    if crate::token_eq(bearer, &state.auth.master_token) {
        return Ok(());
    }
    // A *valid* console session also counts as operator. The
    // cookie must verify against system.db — a forged
    // `jm_console=anything` header must not bypass the admin
    // check (regression: substring sniffing allowed exactly
    // that for member users / API keys).
    if crate::console::valid_session(state, headers).is_some() {
        return Ok(());
    }
    match auth::session_user(state, project, headers) {
        Some(user) if user.role == "admin" => Ok(()),
        _ => Err(err(
            StatusCode::FORBIDDEN,
            "恢复/删除备份需要管理员用户登录",
        )),
    }
}

pub(crate) async fn list(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    Ok(Json(json!({ "backups": list_backups(&state, &project) })))
}

pub(crate) async fn create(
    State(state): State<AppState>,
    Path(project): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    check_project(&project)?;
    let (reason, label) = match &body {
        Some(Json(v)) => (
            v["reason"].as_str().unwrap_or("manual").to_string(),
            v["label"].as_str().unwrap_or("").to_string(),
        ),
        None => ("manual".to_string(), String::new()),
    };
    let reason = if ["manual", "scheduled"].contains(&reason.as_str()) {
        reason
    } else {
        "manual".to_string()
    };
    let label: String = label.chars().take(120).collect();
    let st = state.clone();
    let proj = project.clone();
    let reason2 = reason.clone();
    let info = tokio::task::spawn_blocking(move || create_snapshot(&st, &proj, &reason, &label))
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
        .map_err(|e| {
            crate::logs::emit(
                &state,
                "error",
                "backup",
                Some(&project),
                format!("创建备份失败：{e}"),
                json!({ "reason": reason2 }),
            );
            err(StatusCode::INTERNAL_SERVER_ERROR, &e)
        })?;
    crate::logs::emit(
        &state,
        "info",
        "backup",
        Some(&project),
        "备份快照已创建",
        json!({ "reason": reason2, "backup": info.clone() }),
    );
    Ok((StatusCode::CREATED, Json(info)))
}

pub(crate) async fn delete_one(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    check_project(&project)?;
    guard_destructive(&state, &project, &headers)?;
    if !valid_backup_id(&id) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid backup id"));
    }
    let path = backups_dir(&state, &project).join(format!("{id}.jmbak"));
    std::fs::remove_file(&path).map_err(|_| err(StatusCode::NOT_FOUND, "备份不存在"))?;
    crate::logs::emit(
        &state,
        "warn",
        "backup",
        Some(&project),
        "备份已删除",
        json!({ "backup_id": id }),
    );
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn restore(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    guard_destructive(&state, &project, &headers)?;
    let st = state.clone();
    let proj = project.clone();
    let id2 = id.clone();
    let result = tokio::task::spawn_blocking(move || restore_package(&st, &proj, &id))
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
        .map_err(|e| {
            crate::logs::emit(
                &state,
                "error",
                "backup",
                Some(&project),
                format!("恢复备份失败：{e}"),
                json!({ "backup_id": id2 }),
            );
            err(StatusCode::UNPROCESSABLE_ENTITY, &e)
        })?;
    crate::realtime::publish_project_restored(&state, &project);
    crate::logs::emit(
        &state,
        "warn",
        "backup",
        Some(&project),
        "项目已从备份恢复",
        json!({ "backup_id": id2, "result": result.clone() }),
    );
    Ok(Json(result))
}

pub(crate) async fn download(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> ApiResult<Response> {
    check_project(&project)?;
    if !valid_backup_id(&id) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid backup id"));
    }
    let path = backups_dir(&state, &project).join(format!("{id}.jmbak"));
    let bytes = std::fs::read(&path).map_err(|_| err(StatusCode::NOT_FOUND, "备份不存在"))?;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{project}-{id}.jmbak\""),
        )
        .body(axum::body::Body::from(bytes))
        .expect("response")
        .into_response())
}

pub(crate) async fn import(
    State(state): State<AppState>,
    Path(project): Path<String>,
    bytes: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    check_project(&project)?;
    let st = state.clone();
    let proj = project.clone();
    let info = tokio::task::spawn_blocking(move || import_package(&st, &proj, &bytes))
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
        .map_err(|e| {
            crate::logs::emit(
                &state,
                "error",
                "backup",
                Some(&project),
                format!("导入备份失败：{e}"),
                json!({}),
            );
            err(StatusCode::UNPROCESSABLE_ENTITY, &e)
        })?;
    crate::logs::emit(
        &state,
        "info",
        "backup",
        Some(&project),
        "备份包已导入",
        json!({ "backup": info.clone() }),
    );
    Ok((StatusCode::CREATED, Json(info)))
}

pub(crate) async fn schedule_get(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    Ok(Json(schedule_json(&state, &project)))
}

pub(crate) async fn schedule_put(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    check_project(&project)?;
    let enabled = body["enabled"].as_bool().unwrap_or(false);
    let interval = body["interval_secs"].as_i64().unwrap_or(86400);
    let keep = body["keep"].as_i64().unwrap_or(7);
    if !(10..=31_536_000).contains(&interval) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "interval_secs 须在 10 秒到 365 天之间",
        ));
    }
    if !(1..=365).contains(&keep) {
        return Err(err(StatusCode::BAD_REQUEST, "keep 须在 1 到 365 之间"));
    }
    ensure_schedule_table(&state);
    {
        let db = state.system_db.lock().expect("system db");
        db.execute(
            "INSERT INTO backup_schedules (project, enabled, interval_secs, keep, last_run_at)
             VALUES (?1, ?2, ?3, ?4, 0)
             ON CONFLICT(project) DO UPDATE SET enabled=?2, interval_secs=?3, keep=?4",
            rusqlite::params![project, enabled as i64, interval, keep],
        )
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    }
    crate::logs::emit(
        &state,
        "info",
        "backup",
        Some(&project),
        if enabled {
            "定时备份已启用"
        } else {
            "定时备份已停用"
        },
        json!({ "interval_secs": interval, "keep": keep }),
    );
    Ok(Json(schedule_json(&state, &project)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn package_roundtrip_and_tamper_detection() {
        let pkg = build_package(
            "demo",
            "manual",
            "测试",
            b"fake-db-bytes".to_vec(),
            vec![("f1.txt".into(), b"hello".to_vec())],
        );
        let parsed = verify_package(&pkg).expect("valid package");
        assert_eq!(parsed.manifest["project"], "demo");
        assert_eq!(parsed.entries["files/f1.txt"], b"hello");

        // Flip a payload byte: checksum or structure must reject.
        let mut tampered = pkg.clone();
        let at = tampered.len() / 2;
        tampered[at] ^= 0xFF;
        assert!(verify_package(&tampered).is_err());

        // Path traversal entry names are refused at read time.
        let evil = zip_write(&[
            ("manifest.json".into(), b"{}".to_vec()),
            ("../escape".into(), b"x".to_vec()),
        ]);
        assert!(zip_read(&evil).is_err());
        assert!(!safe_entry_name("files/../project.db"));
        assert!(safe_entry_name("files/123-abc.txt"));
    }
}
