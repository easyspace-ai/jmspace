//! User app installation + permission approval + uninstall.
//!
//! Trust model: import/approve/uninstall are master-token only
//! (the shell drives them from the launcher; no page can call
//! them). Importing a package (local directory or .zip) copies it
//! into the user apps area (`<data-dir>/apps/<id>/`) but grants
//! nothing: the app's capability token is derived from the
//! *approved* permission set (empty until the user approves in
//! the launcher), and every data/AI/functions/tasks check
//! re-checks against that set. Re-importing a new version that
//! declares extra permissions keeps the old approval — the
//! additions stay denied (403) until re-approved. Builtin apps
//! ship with the base and are implicitly approved; they cannot
//! be uninstalled or shadowed by an imported package.

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use jm_contracts::{
    ApiError, AppApproveRequest, AppImportRequest, AppInfo, AppManifest, AppUninstallRequest,
    KNOWN_PERMISSIONS, normalize_permission, valid_project_id,
};
use std::io::Read;
use std::path::{Component, Path as FsPath, PathBuf};

use crate::appgen::{copy_dir, user_apps_dir};
use crate::{
    AppState, app_info, clear_approval, declared_permissions, err, invalidate_registry, random_hex,
    record_approval, scan_manifests, unix_millis,
};

pub(crate) const MAX_PACKAGE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PACKAGE_FILES: usize = 2000;

fn backups_dir(state: &AppState) -> PathBuf {
    state.data_dir.join("app-backups")
}

fn find_manifest(state: &AppState, app_id: &str) -> Option<AppManifest> {
    state.manifests().into_iter().find(|m| m.id == app_id)
}

/// Validate an imported manifest. User apps may declare any known
/// permission (including functions/tasks — that is what approval
/// is for), but unknown names are refused so a typo cannot become
/// a silent grant later.
fn validate_import_manifest(m: &AppManifest, builtin_ids: &[String]) -> Result<(), String> {
    if !valid_project_id(&m.id) || m.id.chars().any(|c| c.is_ascii_uppercase()) {
        return Err(format!("app id 不合法：{:?}（小写字母/数字/连字符）", m.id));
    }
    if builtin_ids.iter().any(|b| b == &m.id) {
        return Err(format!("app id「{}」与内置 APP 冲突，拒绝导入", m.id));
    }
    if m.name.trim().is_empty() || m.name.chars().count() > 60 {
        return Err("应用名为空或过长".into());
    }
    for p in &m.permissions {
        if !KNOWN_PERMISSIONS.contains(&normalize_permission(p).as_str()) {
            return Err(format!(
                "manifest 声明了未知权限「{p}」（已知：{}）",
                KNOWN_PERMISSIONS.join("/")
            ));
        }
    }
    for host in &m.fetch_hosts {
        if host.trim().is_empty() || host.contains('/') || host.contains(char::is_whitespace) {
            return Err(format!("fetch_hosts 条目不合法：{host:?}"));
        }
    }
    Ok(())
}

/// Copy a package directory into staging, skipping VCS/build
/// junk and symlinks, with size/file-count limits.
fn stage_dir(src: &FsPath, dst: &FsPath, budget: &mut (u64, usize)) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in std::fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), ".git" | "node_modules" | "target") {
            continue;
        }
        let ty = entry.file_type().map_err(|e| e.to_string())?;
        if ty.is_symlink() {
            continue; // never follow links out of the package
        }
        let to = dst.join(&name);
        if ty.is_dir() {
            stage_dir(&entry.path(), &to, budget)?;
        } else if ty.is_file() {
            let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
            budget.0 += len;
            budget.1 += 1;
            if budget.0 > MAX_PACKAGE_BYTES || budget.1 > MAX_PACKAGE_FILES {
                return Err("APP 包过大（>64MB 或 >2000 个文件）".into());
            }
            std::fs::copy(entry.path(), &to).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Minimal zip reader (stored + deflate entries, central directory).
// Path traversal, absolute paths and oversized packages are refused.
// ---------------------------------------------------------------------------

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

pub(crate) fn extract_zip(bytes: &[u8], dst: &FsPath) -> Result<(), String> {
    // End of central directory record: scan the tail for PK\x05\x06.
    let tail_start = bytes.len().saturating_sub(65_557);
    let eocd = (tail_start..bytes.len().saturating_sub(21))
        .rev()
        .find(|&i| &bytes[i..i + 4] == b"PK\x05\x06")
        .ok_or("不是合法的 zip 文件")?;
    let count = read_u16(bytes, eocd + 10).ok_or("zip 目录损坏")? as usize;
    let mut at = read_u32(bytes, eocd + 16).ok_or("zip 目录损坏")? as usize;
    if count > MAX_PACKAGE_FILES {
        return Err("APP 包文件数过多".into());
    }
    let mut total: u64 = 0;
    for _ in 0..count {
        if bytes.get(at..at + 4) != Some(b"PK\x01\x02") {
            return Err("zip 目录损坏".into());
        }
        let method = read_u16(bytes, at + 10).ok_or("zip 目录损坏")?;
        let comp_size = read_u32(bytes, at + 20).ok_or("zip 目录损坏")? as usize;
        let raw_size = read_u32(bytes, at + 24).ok_or("zip 目录损坏")? as u64;
        let name_len = read_u16(bytes, at + 28).ok_or("zip 目录损坏")? as usize;
        let extra_len = read_u16(bytes, at + 30).ok_or("zip 目录损坏")? as usize;
        let comment_len = read_u16(bytes, at + 32).ok_or("zip 目录损坏")? as usize;
        let local_at = read_u32(bytes, at + 42).ok_or("zip 目录损坏")? as usize;
        let name = String::from_utf8_lossy(
            bytes
                .get(at + 46..at + 46 + name_len)
                .ok_or("zip 目录损坏")?,
        )
        .replace('\\', "/");
        at += 46 + name_len + extra_len + comment_len;
        if name.ends_with('/') {
            continue; // directory entry
        }
        // Zip-slip guard: only plain relative paths inside dst.
        let rel = FsPath::new(&name);
        if rel.is_absolute() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
            return Err(format!("zip 条目路径不安全：{name}"));
        }
        if rel
            .components()
            .any(|c| matches!(c, Component::Normal(n) if n == ".git" || n == "node_modules"))
        {
            continue;
        }
        total += raw_size;
        if total > MAX_PACKAGE_BYTES {
            return Err("APP 包过大（>64MB）".into());
        }
        // Local header: name/extra lengths may differ from central.
        if bytes.get(local_at..local_at + 4) != Some(b"PK\x03\x04") {
            return Err("zip 条目损坏".into());
        }
        let lname = read_u16(bytes, local_at + 26).ok_or("zip 条目损坏")? as usize;
        let lextra = read_u16(bytes, local_at + 28).ok_or("zip 条目损坏")? as usize;
        let data_at = local_at + 30 + lname + lextra;
        let comp = bytes
            .get(data_at..data_at + comp_size)
            .ok_or("zip 条目损坏")?;
        let data: Vec<u8> = match method {
            0 => comp.to_vec(),
            8 => {
                let mut out = Vec::with_capacity(raw_size as usize);
                flate2::read::DeflateDecoder::new(comp)
                    .take(MAX_PACKAGE_BYTES + 1)
                    .read_to_end(&mut out)
                    .map_err(|e| format!("zip 解压失败：{e}"))?;
                out
            }
            other => return Err(format!("zip 压缩方式不支持（method {other}）")),
        };
        if data.len() as u64 != raw_size {
            return Err("zip 条目大小不一致".into());
        }
        let to = dst.join(rel);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&to, &data).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Package root inside staging: the staging dir itself, or a
/// single top-level folder wrapping the manifest (common zip shape).
fn package_root(staging: &FsPath) -> Option<PathBuf> {
    if staging.join("manifest.json").is_file() {
        return Some(staging.to_path_buf());
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(staging)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    if dirs.len() == 1 && dirs[0].join("manifest.json").is_file() {
        return dirs.pop();
    }
    None
}

/// POST /api/apps/import — master only. Installs (or updates) a
/// user app from a local directory/.zip. New apps start
/// unapproved; updates keep the previous approval, so added
/// permissions stay denied until re-approved.
pub(crate) async fn import_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<AppImportRequest>,
) -> Result<(StatusCode, Json<AppInfo>), (StatusCode, Json<ApiError>)> {
    let src = PathBuf::from(req.path.trim());
    if req.path.trim().is_empty() || !src.exists() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            &format!("路径不存在：{}", req.path),
        ));
    }
    let staging = state.data_dir.join("app-imports").join(format!(
        "import-{}-{}",
        unix_millis(),
        random_hex(4)
    ));
    let staged = (|| -> Result<PathBuf, String> {
        std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
        if src.is_dir() {
            stage_dir(&src, &staging, &mut (0, 0))?;
        } else if src
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
        {
            let meta = std::fs::metadata(&src).map_err(|e| e.to_string())?;
            if meta.len() > MAX_PACKAGE_BYTES {
                return Err("APP 包过大（>64MB）".into());
            }
            let bytes = std::fs::read(&src).map_err(|e| e.to_string())?;
            extract_zip(&bytes, &staging)?;
        } else {
            return Err("只支持本地目录或 .zip 包".into());
        }
        package_root(&staging)
            .ok_or_else(|| "包里找不到 manifest.json（应在包根目录或唯一顶层文件夹内）".to_string())
    })();
    let root = match staged {
        Ok(root) => root,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(err(StatusCode::BAD_REQUEST, &e));
        }
    };
    let result = install_from_root(&state, &root, "user", &req.path, &headers);
    let _ = std::fs::remove_dir_all(&staging);
    if let Ok(info) = &result {
        crate::logs::emit(
            &state,
            "info",
            "app",
            Some(&info.id),
            format!("导入 APP {}（本地包，待批准权限）", info.id),
            serde_json::json!({ "origin": req.path, "version": info.version }),
        );
    }
    result.map(|info| (StatusCode::CREATED, Json(info)))
}

/// Install a staged package root (manifest.json at `root`) into
/// the user apps area under the given source/origin labels. This
/// is the single funnel for local import, store catalog, URL and
/// GitHub installs: same manifest validation, same backup-on-
/// update, and the approval record is never touched here, so a
/// new app (or new permissions in an update) stays pending until
/// the user approves in the launcher/store.
pub(crate) fn install_from_root(
    state: &AppState,
    root: &FsPath,
    source: &str,
    origin: &str,
    headers: &HeaderMap,
) -> Result<AppInfo, (StatusCode, Json<ApiError>)> {
    let mut manifest: AppManifest = std::fs::read_to_string(root.join("manifest.json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "manifest.json 不是合法 JSON"))?;
    let builtin_ids: Vec<String> = scan_manifests(&state.apps_dir)
        .into_iter()
        .map(|m| m.id)
        .collect();
    validate_import_manifest(&manifest, &builtin_ids)
        .map_err(|e| err(StatusCode::BAD_REQUEST, &e))?;
    // Servable shape: dist/index.html, or index.html at the
    // package root (zero-build static app).
    if !root.join("dist/index.html").is_file() {
        if root.join("index.html").is_file() {
            manifest.static_app = true;
        } else {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "包里没有可运行的前端（需要 dist/index.html 或根目录 index.html）",
            ));
        }
    }
    if manifest.entry.is_empty() {
        manifest.entry = "index.html".to_string();
    }
    // Source/origin are stamped by the daemon from the actual
    // install channel; a package cannot label itself trusted.
    manifest.source = source.to_string();
    manifest.origin = origin.to_string();
    std::fs::write(
        root.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap_or_default(),
    )
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;

    let target = user_apps_dir(state).join(&manifest.id);
    if target.join("manifest.json").is_file() {
        let old_version = scan_manifests(&user_apps_dir(state))
            .into_iter()
            .find(|m| m.id == manifest.id)
            .map(|m| m.version)
            .unwrap_or_else(|| "0.0.0".to_string());
        let backup = backups_dir(state)
            .join(&manifest.id)
            .join(format!("v{old_version}-{}", unix_millis()));
        copy_dir(&target, &backup)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
        std::fs::remove_dir_all(&target)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    }
    copy_dir(root, &target).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    invalidate_registry(state);
    crate::tasks::sync_manifest_jobs(state);
    let installed = find_manifest(state, &manifest.id)
        .ok_or_else(|| err(StatusCode::INTERNAL_SERVER_ERROR, "导入后注册表读取失败"))?;
    Ok(app_info(state, &installed, headers))
}

/// Install from in-memory zip bytes (URL/GitHub download): same
/// zip-slip/size guards as local .zip import, then the funnel.
pub(crate) fn install_zip_bytes(
    state: &AppState,
    bytes: &[u8],
    source: &str,
    origin: &str,
    headers: &HeaderMap,
) -> Result<AppInfo, (StatusCode, Json<ApiError>)> {
    if bytes.len() as u64 > MAX_PACKAGE_BYTES {
        return Err(err(StatusCode::BAD_REQUEST, "APP 包过大（>64MB）"));
    }
    if !bytes.starts_with(b"PK\x03\x04") {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "下载内容不是 zip 包（缺少 PK 头）",
        ));
    }
    let staging = state.data_dir.join("app-imports").join(format!(
        "store-{}-{}",
        unix_millis(),
        random_hex(4)
    ));
    let staged = (|| -> Result<PathBuf, String> {
        std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
        extract_zip(bytes, &staging)?;
        package_root(&staging)
            .ok_or_else(|| "包里找不到 manifest.json（应在包根目录或唯一顶层文件夹内）".to_string())
    })();
    let result = match staged {
        Ok(root) => install_from_root(state, &root, source, origin, headers),
        Err(e) => Err(err(StatusCode::BAD_REQUEST, &e)),
    };
    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// Install from in-memory files (store catalog templates shipped
/// with the daemon): writes them to staging, then the funnel.
pub(crate) fn install_files(
    state: &AppState,
    files: &[(&str, &str)],
    source: &str,
    origin: &str,
    headers: &HeaderMap,
) -> Result<AppInfo, (StatusCode, Json<ApiError>)> {
    let staging = state.data_dir.join("app-imports").join(format!(
        "store-{}-{}",
        unix_millis(),
        random_hex(4)
    ));
    let staged = (|| -> Result<(), String> {
        for (name, content) in files {
            let rel = FsPath::new(name);
            if rel.is_absolute() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
                return Err(format!("模板文件路径不安全：{name}"));
            }
            let to = staging.join(rel);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::write(&to, content).map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    let result = match staged {
        Ok(()) => install_from_root(state, &staging, source, origin, headers),
        Err(e) => Err(err(StatusCode::BAD_REQUEST, &e)),
    };
    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// POST /api/apps/{app_id}/approve — master only. Approves the
/// declared permissions (or the given subset). This is the user
/// decision the launcher dialog collects.
pub(crate) async fn approve_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(app_id): Path<String>,
    Json(req): Json<AppApproveRequest>,
) -> Result<Json<AppInfo>, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(&app_id) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid app id"));
    }
    let manifest =
        find_manifest(&state, &app_id).ok_or_else(|| err(StatusCode::NOT_FOUND, "APP 不存在"))?;
    let declared = declared_permissions(&manifest);
    let approved = match req.permissions {
        Some(list) => {
            let mut out: Vec<String> = Vec::new();
            for p in list {
                let p = normalize_permission(&p);
                if !declared.contains(&p) {
                    return Err(err(
                        StatusCode::BAD_REQUEST,
                        &format!("权限「{p}」不在该 APP 的 manifest 声明里"),
                    ));
                }
                if !out.contains(&p) {
                    out.push(p);
                }
            }
            out
        }
        None => declared,
    };
    if manifest.source != "builtin" {
        record_approval(&state, &app_id, &approved);
    }
    crate::logs::emit(
        &state,
        "info",
        "app",
        Some(&app_id),
        format!("批准 APP {app_id} 权限"),
        serde_json::json!({ "permissions": approved }),
    );
    invalidate_registry(&state);
    crate::tasks::sync_manifest_jobs(&state);
    Ok(Json(app_info(&state, &manifest, &headers)))
}

/// POST /api/apps/{app_id}/uninstall — master only. Removes the
/// package and its approval record; project data survives unless
/// `delete_data` is set (reinstalling then finds the data, but
/// permissions must be approved again).
pub(crate) async fn uninstall_app(
    State(state): State<AppState>,
    Path(app_id): Path<String>,
    Json(req): Json<AppUninstallRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(&app_id) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid app id"));
    }
    let manifest =
        find_manifest(&state, &app_id).ok_or_else(|| err(StatusCode::NOT_FOUND, "APP 不存在"))?;
    if manifest.source == "builtin" {
        return Err(err(StatusCode::FORBIDDEN, "内置 APP 不能卸载"));
    }
    let target = user_apps_dir(&state).join(&app_id);
    std::fs::remove_dir_all(&target)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let _ = std::fs::remove_dir_all(backups_dir(&state).join(&app_id));
    clear_approval(&state, &app_id);
    if req.delete_data {
        // Close pooled project connections before deleting;
        // the guard blocks new opens until files are gone.
        let _evict = state.evict_db(&app_id);
        let projects = state.data_dir.join("projects");
        let _ = std::fs::remove_file(projects.join(format!("{app_id}.db")));
        let _ = std::fs::remove_file(projects.join(format!("{app_id}.db-wal")));
        let _ = std::fs::remove_file(projects.join(format!("{app_id}.db-shm")));
        let _ = std::fs::remove_dir_all(projects.join(format!("{app_id}-files")));
        let db = state.system_db.lock().expect("system db");
        let _ = db.execute(
            "DELETE FROM job_runs WHERE project = ?1",
            rusqlite::params![app_id],
        );
        let _ = db.execute(
            "DELETE FROM jobs WHERE project = ?1",
            rusqlite::params![app_id],
        );
    }
    invalidate_registry(&state);
    crate::tasks::sync_manifest_jobs(&state);
    crate::logs::emit(
        &state,
        "warn",
        "app",
        Some(&app_id),
        format!("卸载 APP {app_id}"),
        serde_json::json!({ "delete_data": req.delete_data }),
    );
    Ok(Json(serde_json::json!({
        "uninstalled": app_id,
        "data_deleted": req.delete_data,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(id: &str, perms: &[&str]) -> AppManifest {
        AppManifest {
            id: id.into(),
            name: id.into(),
            version: "0.1.0".into(),
            description: String::new(),
            entry: "index.html".into(),
            permissions: perms.iter().map(|s| s.to_string()).collect(),
            icon: String::new(),
            color: String::new(),
            fetch_hosts: Vec::new(),
            schedules: Vec::new(),
            static_app: true,
            source: "user".into(),
            origin: String::new(),
            require_auth: false,
            ai_profiles: Vec::new(),
            public_functions: Vec::new(),
        }
    }

    #[test]
    fn import_manifest_validation() {
        let builtins = vec!["notes".to_string()];
        assert!(validate_import_manifest(&manifest("crm", &["data.kv"]), &builtins).is_ok());
        assert!(
            validate_import_manifest(&manifest("crm", &["functions", "tasks"]), &builtins).is_ok()
        );
        for bad in [
            manifest("notes", &["data.kv"]),
            manifest("CRM", &["data.kv"]),
            manifest("../etc", &["data.kv"]),
            manifest("crm", &["root"]),
            manifest("crm", &["data.kv", "shell.exec"]),
        ] {
            assert!(
                validate_import_manifest(&bad, &builtins).is_err(),
                "{bad:?}"
            );
        }
    }

    /// Build a tiny stored-entry zip in memory.
    fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let local_at = out.len() as u32;
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // stored
            out.extend_from_slice(&0u16.to_le_bytes()); // time
            out.extend_from_slice(&0u16.to_le_bytes()); // date
            out.extend_from_slice(&0u32.to_le_bytes()); // crc (unchecked)
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);

            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes()); // extra
            central.extend_from_slice(&0u16.to_le_bytes()); // comment
            central.extend_from_slice(&0u16.to_le_bytes()); // disk
            central.extend_from_slice(&0u16.to_le_bytes()); // int attrs
            central.extend_from_slice(&0u32.to_le_bytes()); // ext attrs
            central.extend_from_slice(&local_at.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_at = out.len() as u32;
        let cd_len = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_len.to_le_bytes());
        out.extend_from_slice(&cd_at.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn zip_extract_and_slip_guard() {
        let dir = std::env::temp_dir().join(format!("jm-zip-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let zip = stored_zip(&[
            ("manifest.json", b"{}"),
            ("sub/index.html", b"<html></html>"),
        ]);
        extract_zip(&zip, &dir).unwrap();
        assert!(dir.join("manifest.json").is_file());
        assert!(dir.join("sub/index.html").is_file());
        let evil = stored_zip(&[("../escape.txt", b"x")]);
        assert!(extract_zip(&evil, &dir).is_err());
        assert!(!dir.parent().unwrap().join("escape.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
