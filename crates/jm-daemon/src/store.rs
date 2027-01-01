//! APP store: curated catalog + URL/GitHub installs.
//!
//! Trust model: every endpoint here is master-token only (the
//! shell drives it from base://store). Installing never grants
//! anything by itself — packages land through the same funnel as
//! local import (install.rs), so permission approval in the
//! launcher/store is still the user's decision, and updates keep
//! the previous approval (added permissions stay pending).
//!
//! Sources, labelled on the installed manifest (`source`/`origin`,
//! stamped by the daemon, never trusted from the package):
//! - "store": curated single-file templates shipped inside the
//!   daemon binary (store/catalog.json + store/*.html), so the
//!   catalog works offline and standalone.
//! - "url": an https .zip the user pasted. SSRF-checked like
//!   webhooks (every resolved address vetted, redirects manually
//!   re-validated hop by hop, size-capped streaming read).
//! - "github": owner/repo[@ref] (or a github.com URL) fetched as
//!   a codeload zipball; the repo must carry manifest.json at its
//!   root (the zipball's single top folder is unwrapped by the
//!   shared package-root logic).
//!
//! Dev/test escape hatches (documented, off by default):
//! JM_STORE_ALLOW_INSECURE=1 permits http:// and private/loopback
//! download targets; JM_STORE_GITHUB_BASE overrides the codeload
//! base URL (used by the verify script's local zip server).

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use jm_contracts::{ApiError, AppInfo};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Read;
use std::time::Duration;

use crate::install::{MAX_PACKAGE_BYTES, install_files, install_zip_bytes};
use crate::{AppState, app_info, err};

const CATALOG_JSON: &str = include_str!("../store/catalog.json");

fn template_html(name: &str) -> Option<&'static str> {
    match name {
        "crm.html" => Some(include_str!("../store/crm.html")),
        "ledger.html" => Some(include_str!("../store/ledger.html")),
        "habits.html" => Some(include_str!("../store/habits.html")),
        _ => None,
    }
}

fn catalog_entries() -> Vec<Value> {
    serde_json::from_str::<Value>(CATALOG_JSON)
        .ok()
        .and_then(|v| v.get("apps").and_then(|a| a.as_array()).cloned())
        .unwrap_or_default()
}

/// Numeric dotted-version compare: -1/0/1. Non-numeric segments
/// compare lexically after numeric ones; missing segments = 0.
fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let seg = |v: &str| -> Vec<String> {
        v.trim_start_matches('v')
            .split(['.', '-', '+'])
            .map(|s| s.to_string())
            .collect()
    };
    let (sa, sb) = (seg(a), seg(b));
    for i in 0..sa.len().max(sb.len()) {
        let x = sa.get(i).map(|s| s.as_str()).unwrap_or("0");
        let y = sb.get(i).map(|s| s.as_str()).unwrap_or("0");
        let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
            (Ok(nx), Ok(ny)) => nx.cmp(&ny),
            _ => x.cmp(y),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// GET /api/store/catalog — master only. Curated entries merged
/// with installed state (version, approval, update available).
pub(crate) async fn catalog(State(state): State<AppState>, headers: HeaderMap) -> Json<Value> {
    let installed: std::collections::HashMap<String, AppInfo> = state
        .manifests()
        .into_iter()
        .map(|m| (m.id.clone(), app_info(&state, &m, &headers)))
        .collect();
    let apps: Vec<Value> = catalog_entries()
        .into_iter()
        .map(|mut e| {
            let id = e.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let version = e
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(info) = installed.get(id) {
                let update =
                    compare_versions(&version, &info.version) == std::cmp::Ordering::Greater;
                if let Some(obj) = e.as_object_mut() {
                    obj.insert("installed".into(), json!(true));
                    obj.insert("installed_version".into(), json!(info.version));
                    obj.insert("approval_state".into(), json!(info.approval_state));
                    obj.insert(
                        "pending_permissions".into(),
                        json!(info.pending_permissions),
                    );
                    obj.insert("update_available".into(), json!(update));
                    obj.insert("installed_source".into(), json!(info.source));
                    obj.insert("installed_origin".into(), json!(info.origin));
                }
            } else if let Some(obj) = e.as_object_mut() {
                obj.insert("installed".into(), json!(false));
                obj.insert("update_available".into(), json!(false));
            }
            e
        })
        .collect();
    Json(json!({ "apps": apps }))
}

#[derive(Deserialize)]
pub(crate) struct StoreInstallRequest {
    kind: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    repo: String,
}

fn allow_insecure() -> bool {
    std::env::var("JM_STORE_ALLOW_INSECURE").is_ok_and(|v| v == "1")
}

/// Validate a download URL before fetching: https only (unless
/// the dev escape hatch), no embedded credentials, SSRF vetting
/// of every resolved address via the headless checker.
fn validate_download_url(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() || url.len() > 2048 {
        return Err("下载地址为空或过长".into());
    }
    if url.contains(char::is_whitespace) {
        return Err("下载地址含空白字符".into());
    }
    let insecure = allow_insecure();
    if !url.starts_with("https://") && !(insecure && url.starts_with("http://")) {
        return Err("只支持 https:// 下载地址".into());
    }
    // Embedded credentials (https://user:pass@host) are refused:
    // they leak into logs/origin labels and enable confusion.
    let authority = url
        .split("://")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("");
    if authority.contains('@') {
        return Err("下载地址不能带用户名/密码".into());
    }
    jm_headless::validate_outbound_url(url, insecure)
        .map_err(|e| format!("下载地址未通过 SSRF 校验：{e}"))
}

/// Download a zip with manual redirect handling: every hop is
/// re-validated (scheme + SSRF), body is size-capped while
/// streaming. Blocking; call via spawn_blocking.
fn download_zip(url: &str) -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(60)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into();
    let mut current = url.trim().to_string();
    for hop in 0..=3 {
        validate_download_url(&current)?;
        let mut resp = agent
            .get(&current)
            .header("user-agent", "jmspace-store")
            .call()
            .map_err(|e| format!("下载失败：{e}"))?;
        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            let location = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or("下载重定向缺少 Location")?
                .to_string();
            if hop == 3 {
                return Err("下载重定向次数过多".into());
            }
            current = resolve_redirect(&current, &location).ok_or("下载重定向地址不合法")?;
            continue;
        }
        if status != 200 {
            return Err(format!("下载失败：HTTP {status}"));
        }
        if let Some(len) = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            && len > MAX_PACKAGE_BYTES
        {
            return Err("APP 包过大（>64MB）".into());
        }
        let mut bytes = Vec::new();
        resp.body_mut()
            .as_reader()
            .take(MAX_PACKAGE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("下载读取失败：{e}"))?;
        if bytes.len() as u64 > MAX_PACKAGE_BYTES {
            return Err("APP 包过大（>64MB）".into());
        }
        return Ok(bytes);
    }
    Err("下载重定向次数过多".into())
}

/// Resolve a redirect Location (absolute or root-relative).
fn resolve_redirect(base: &str, location: &str) -> Option<String> {
    if location.starts_with("https://") || location.starts_with("http://") {
        return Some(location.to_string());
    }
    if let Some(path) = location.strip_prefix('/') {
        let (scheme, rest) = base.split_once("://")?;
        let authority = rest.split('/').next()?;
        return Some(format!("{scheme}://{authority}/{path}"));
    }
    None
}

/// Parse "owner/repo", "owner/repo@ref", or a github.com URL into
/// (owner, repo, ref). Ref defaults to "main" (caller retries
/// "master" on 404 when the user did not name a ref).
fn parse_github(input: &str) -> Result<(String, String, Option<String>), String> {
    let mut s = input.trim().trim_end_matches('/').to_string();
    for prefix in [
        "https://github.com/",
        "http://github.com/",
        "git@github.com:",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.to_string();
            break;
        }
    }
    s = s.trim_end_matches(".git").to_string();
    let (path, git_ref) = match s.split_once('@') {
        Some((p, r)) if !r.is_empty() => (p.to_string(), Some(r.to_string())),
        _ => (s.clone(), None),
    };
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() != 2 {
        return Err("GitHub 仓库格式应为 owner/repo（可加 @分支）或仓库 URL".into());
    }
    let valid = |p: &str| {
        !p.is_empty()
            && p.len() <= 100
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            && !p.starts_with('.')
    };
    if !valid(parts[0]) || !valid(parts[1]) {
        return Err("GitHub owner/repo 含不合法字符".into());
    }
    if let Some(r) = &git_ref
        && (r.len() > 100
            || !r
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/')))
    {
        return Err("GitHub 分支名不合法".into());
    }
    Ok((parts[0].to_string(), parts[1].to_string(), git_ref))
}

fn github_zip_url(owner: &str, repo: &str, git_ref: &str) -> String {
    if let Ok(base) = std::env::var("JM_STORE_GITHUB_BASE")
        && !base.trim().is_empty()
    {
        return format!(
            "{}/{owner}/{repo}/zip/{git_ref}",
            base.trim_end_matches('/')
        );
    }
    format!("https://codeload.github.com/{owner}/{repo}/zip/refs/heads/{git_ref}")
}

fn install_catalog(
    state: &AppState,
    id: &str,
    headers: &HeaderMap,
) -> Result<AppInfo, (StatusCode, Json<ApiError>)> {
    let entry = catalog_entries()
        .into_iter()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id))
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "精选目录里没有这个 APP"))?;
    let template = entry.get("template").and_then(|v| v.as_str()).unwrap_or("");
    let html = template_html(template)
        .ok_or_else(|| err(StatusCode::INTERNAL_SERVER_ERROR, "精选模板缺失"))?;
    let manifest = json!({
        "id": entry.get("id"),
        "name": entry.get("name"),
        "version": entry.get("version"),
        "description": entry.get("description"),
        "entry": "index.html",
        "permissions": entry.get("permissions").cloned().unwrap_or(json!([])),
        "icon": entry.get("icon"),
        "color": entry.get("color"),
        "static": true,
    });
    let manifest_json = serde_json::to_string_pretty(&manifest).unwrap_or_default();
    install_files(
        state,
        &[("manifest.json", &manifest_json), ("index.html", html)],
        "store",
        &format!("精选目录 · {id}"),
        headers,
    )
}

/// POST /api/store/install — master only.
pub(crate) async fn install(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<StoreInstallRequest>,
) -> Result<(StatusCode, Json<AppInfo>), (StatusCode, Json<ApiError>)> {
    let info = match req.kind.as_str() {
        "catalog" => install_catalog(&state, req.id.trim(), &headers)?,
        "url" => {
            let url = req.url.trim().to_string();
            validate_download_url(&url).map_err(|e| err(StatusCode::BAD_REQUEST, &e))?;
            let bytes = tokio::task::spawn_blocking(move || download_zip(&url))
                .await
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
                .map_err(|e| err(StatusCode::BAD_GATEWAY, &e))?;
            install_zip_bytes(&state, &bytes, "url", req.url.trim(), &headers)?
        }
        "github" => {
            let (owner, repo, git_ref) =
                parse_github(&req.repo).map_err(|e| err(StatusCode::BAD_REQUEST, &e))?;
            let refs: Vec<String> = match &git_ref {
                Some(r) => vec![r.clone()],
                None => vec!["main".to_string(), "master".to_string()],
            };
            let mut last_err = String::new();
            let mut installed = None;
            for r in &refs {
                let url = github_zip_url(&owner, &repo, r);
                let dl = tokio::task::spawn_blocking(move || download_zip(&url)).await;
                match dl {
                    Ok(Ok(bytes)) => {
                        installed = Some(install_zip_bytes(
                            &state,
                            &bytes,
                            "github",
                            &format!("github.com/{owner}/{repo}@{r}"),
                            &headers,
                        )?);
                        break;
                    }
                    Ok(Err(e)) => last_err = e,
                    Err(e) => last_err = e.to_string(),
                }
            }
            installed.ok_or_else(|| {
                err(
                    StatusCode::BAD_GATEWAY,
                    &format!("从 GitHub 下载失败：{last_err}"),
                )
            })?
        }
        other => {
            return Err(err(
                StatusCode::BAD_REQUEST,
                &format!("未知安装方式：{other}（catalog/url/github）"),
            ));
        }
    };
    crate::logs::emit(
        &state,
        "info",
        "app",
        Some(&info.id),
        format!("商店安装 APP {}（{}）", info.id, req.kind),
        serde_json::json!({ "version": info.version, "source": info.source }),
    );
    Ok((StatusCode::CREATED, Json(info)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    #[test]
    fn version_compare() {
        assert_eq!(compare_versions("1.0.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.1.0", "1.0.9"), Ordering::Greater);
        assert_eq!(compare_versions("v2", "1.9.9"), Ordering::Greater);
        assert_eq!(compare_versions("0.9", "1.0"), Ordering::Less);
        assert_eq!(compare_versions("1.0", "1.0.0"), Ordering::Equal);
    }

    #[test]
    fn github_parse() {
        assert_eq!(
            parse_github("easyspace-ai/jmspace").unwrap(),
            ("easyspace-ai".into(), "jmspace".into(), None)
        );
        assert_eq!(parse_github("https://github.com/a/b.git").unwrap().1, "b");
        assert_eq!(parse_github("a/b@dev").unwrap().2.as_deref(), Some("dev"));
        for bad in ["", "onlyone", "a/b/c", "../etc", "a b/c", "a/"] {
            assert!(parse_github(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn download_url_validation() {
        // https public shape passes scheme/credential checks up to
        // DNS; use literal private IPs for deterministic refusal.
        assert!(validate_download_url("http://example.com/a.zip").is_err());
        assert!(validate_download_url("https://user:pass@example.com/a.zip").is_err());
        assert!(validate_download_url("https://127.0.0.1/a.zip").is_err());
        assert!(validate_download_url("https://169.254.169.254/latest").is_err());
        assert!(validate_download_url("ftp://example.com/a.zip").is_err());
        assert!(validate_download_url("").is_err());
    }

    #[test]
    fn catalog_is_well_formed() {
        let entries = catalog_entries();
        assert!(entries.len() >= 3);
        for e in &entries {
            let template = e.get("template").and_then(|v| v.as_str()).unwrap();
            assert!(template_html(template).is_some(), "{template}");
            assert!(e.get("id").and_then(|v| v.as_str()).is_some());
            assert!(e.get("permissions").is_some());
        }
    }
}
