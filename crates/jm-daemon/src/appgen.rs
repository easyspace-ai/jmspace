//! AI-generated apps: generate -> preview draft -> user confirms
//! -> install into the user apps area (`<data-dir>/apps/`), with
//! version backup + rollback on revise.
//!
//! Trust model: generation/install endpoints are master-token
//! only (the shell drives them; no page can call them). The model
//! output is untrusted: manifest fields are validated against a
//! permission allowlist (frontend-only permissions, never
//! `functions`/`tasks`), and the single-file HTML passes a static
//! check (no external resources, no eval/Function constructor, no
//! localStorage/cookies, data only via the collections/KV API).
//! That check is defense in depth, not a sandbox proof: the real
//! boundaries are the per-app capability token (own project only,
//! manifest permissions re-checked per request) and the
//! restrictive CSP the daemon serves AI apps with
//! (`connect-src 'self'`, no external loads). Each app (and each
//! draft preview) is served from its own origin
//! (`<app_id>.localhost:<port>`), so a malicious generated app
//! cannot fetch another app's index page to read its injected
//! token — cross-origin reads are blocked and the daemon sends
//! no CORS headers. Installing a draft records the user's
//! sidebar confirmation as the permission approval; a revision
//! that adds permissions needs approval again before the new
//! ones take effect. Nothing is saved before confirmation: drafts
//! live under `<data-dir>/app-drafts/` and are not in the registry.

use axum::{
    Json,
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jm_contracts::{
    ApiError, AppDraftInfo, AppGenerateRequest, AppInstallResponse, AppManifest,
    GENERATED_APP_PERMISSIONS, normalize_permission, valid_project_id,
};
use std::path::{Path as FsPath, PathBuf};

use crate::{
    AI_NOT_CONFIGURED, AppState, ai_upstream, app_info, app_origin_url_for, app_token,
    declared_permissions, err, invalidate_registry, load_ai_config, random_hex, record_approval,
    request_token, scan_manifests, token_eq, unix_millis,
};

/// CSP served with AI-generated apps (preview and installed).
pub(crate) const AI_APP_CSP: &str = "default-src 'self' 'unsafe-inline'; \
    connect-src 'self'; img-src 'self' data:; font-src 'self' data:; \
    frame-src 'none'; object-src 'none'; base-uri 'none'";

pub(crate) fn user_apps_dir(state: &AppState) -> PathBuf {
    state.data_dir.join("apps")
}

/// Manifests of uninstalled drafts. Their capability tokens are
/// honored by the data/AI auth checks so preview data lands in the
/// app's real project, but drafts never appear in the registry.
pub(crate) fn draft_manifests(state: &AppState) -> Vec<AppManifest> {
    scan_manifests(&drafts_dir(state))
}

fn drafts_dir(state: &AppState) -> PathBuf {
    state.data_dir.join("app-drafts")
}

fn backups_dir(state: &AppState) -> PathBuf {
    state.data_dir.join("app-backups")
}

/// Master-token-only guard for generate/install/rollback. When
/// auth is disabled (--no-auth dev escape hatch) everything is
/// open, consistent with the rest of the daemon.
pub(crate) async fn master_auth(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if !state.auth.enabled {
        return next.run(req).await;
    }
    match request_token(&req) {
        Some(t) if token_eq(&t, &state.auth.master_token) => next.run(req).await,
        Some(_) => err(
            StatusCode::FORBIDDEN,
            "AI 生成/安装 APP 只能由底座外壳（主令牌）操作",
        )
        .into_response(),
        None => err(StatusCode::UNAUTHORIZED, "missing capability token").into_response(),
    }
}

// ---------------------------------------------------------------------------
// Generation
// ---------------------------------------------------------------------------

const GENERATE_SYSTEM_PROMPT: &str = "你是 jmspace 本地应用底座的 APP 生成器。用户描述想要的应用，你输出恰好一个 JSON 对象，只输出 JSON，不要解释、不要代码块。\n\
JSON 字段：{\"id\":\"小写英文id\",\"name\":\"中文名\",\"description\":\"一句话描述\",\"icon\":\"一个emoji\",\"color\":\"#rrggbb\",\"permissions\":[\"data.collections\"],\"html\":\"完整的单文件 HTML\"}\n\
硬性规范：\n\
- id 只能是小写字母开头的小写字母/数字/连字符，如 crm、habit-tracker。\n\
- permissions 只能从 [\"data.collections\",\"data.kv\",\"files\",\"ai.chat\"] 里选最小集，通常只要 data.collections。\n\
- html 是完整单文件页面：内联 <style> 和 <script>，禁止任何外部资源（无 CDN、无外链脚本/样式/字体/图片、无 http:// 或 https:// 地址）。\n\
- 数据必须存底座：页面打开时 daemon 已注入 window.__JM_APP__ = {appId, project, token, permissions}。用 fetch 调同源 API：\n\
  列表 GET /api/projects/{project}/collections/{集合名} 返回 {documents:[...]}；新建 POST 同路径，body 是带字符串 id 的 JSON 文档；更新 PUT /api/projects/{project}/collections/{集合名}/{id}；删除 DELETE 同路径。\n\
  每个请求带 header authorization: 'Bearer ' + window.__JM_APP__.token。project 取 window.__JM_APP__.project，不要写死。\n\
- 禁止 eval、new Function、document.write、localStorage、document.cookie、XMLHttpRequest、WebSocket、sendBeacon；只用 fetch 同源相对路径。\n\
- 渲染用户输入时必须转义 HTML。界面中文、简洁好看，包含新增/列表/删除等完整可用功能，打开即加载已有数据。\n\
- 不要使用模板字符串里嵌套的反引号冲突；代码保持简单可靠。";

const REVISE_SYSTEM_PROMPT: &str = "你是 jmspace 本地应用底座的 APP 生成器，正在修订一个已有的 AI 生成 APP。输出恰好一个 JSON 对象，只输出 JSON，不要解释、不要代码块。\n\
JSON 字段：{\"id\":\"与原应用相同\",\"name\":\"中文名\",\"description\":\"一句话描述\",\"icon\":\"一个emoji\",\"color\":\"#rrggbb\",\"permissions\":[\"data.collections\"],\"html\":\"修订后的完整单文件 HTML\"}\n\
硬性规范与新建相同：单文件、内联样式脚本、禁止外部资源与 http:// https:// 地址、数据走 window.__JM_APP__ 注入令牌的 collections API（project 取 window.__JM_APP__.project）、禁止 eval/new Function/document.write/localStorage/document.cookie/XMLHttpRequest/WebSocket/sendBeacon、转义用户输入。\n\
修订要求：id 必须与原应用一致；集合名和已有文档字段必须保持兼容（旧数据要能继续显示），只能新增字段/功能，不能删改已有字段含义。";

fn bump_version(v: &str) -> String {
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() == 3 {
        if let Ok(patch) = parts[2].parse::<u64>() {
            return format!("{}.{}.{}", parts[0], parts[1], patch + 1);
        }
    }
    "0.1.1".to_string()
}

/// Static check of generated HTML. Returns Err(reason) on the
/// first violation. Case-insensitive substring scan over a
/// lowercased copy — deliberately conservative; the prompt tells
/// the model these rules up front.
pub(crate) fn validate_generated_html(html: &str) -> Result<(), String> {
    if html.len() > 200_000 {
        return Err("生成的页面过大（>200KB）".into());
    }
    let lower = html.to_ascii_lowercase();
    if !lower.contains("<html") || !lower.contains("</html>") {
        return Err("生成的不是完整 HTML 页面".into());
    }
    if !html.contains("__JM_APP__") || !html.contains("/api/projects/") {
        return Err("生成的页面没有使用底座数据 API（window.__JM_APP__ + collections）".into());
    }
    const BANNED: &[(&str, &str)] = &[
        ("<script src", "外链脚本"),
        ("<link", "外链样式/资源"),
        ("http://", "外部地址"),
        ("https://", "外部地址"),
        ("eval(", "eval"),
        ("new function", "Function 构造器"),
        ("document.write", "document.write"),
        ("localstorage", "localStorage（数据须存底座）"),
        ("sessionstorage", "sessionStorage（数据须存底座）"),
        ("document.cookie", "document.cookie"),
        ("xmlhttprequest", "XMLHttpRequest（只用同源 fetch）"),
        ("websocket", "WebSocket"),
        ("sendbeacon", "sendBeacon"),
        ("window.parent", "window.parent"),
        ("window.top", "window.top"),
        ("import(", "动态 import"),
        ("@import", "CSS @import"),
        ("url(", "CSS url() 外部资源"),
    ];
    for (needle, label) in BANNED {
        if lower.contains(needle) {
            return Err(format!("生成的页面包含被禁止的内容：{label}"));
        }
    }
    Ok(())
}

/// Validate model-produced manifest fields + HTML and build the
/// manifest to persist. `existing` is the app being revised.
/// Also used for MCP-submitted apps (external AI writes the code,
/// same allowlist + static check; caller re-stamps source="mcp").
pub(crate) fn validate_generated(
    v: &serde_json::Value,
    builtin_ids: &[String],
    existing: Option<&AppManifest>,
) -> Result<(AppManifest, String), String> {
    let get = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let id = get("id");
    let name = get("name");
    let html = v
        .get("html")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    if !valid_project_id(&id)
        || !id.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        || id.chars().any(|c| c.is_ascii_uppercase())
        || id.len() > 41
    {
        return Err(format!("生成的 app id 不合法：{id:?}"));
    }
    if name.is_empty() || name.chars().count() > 40 {
        return Err("生成的应用名为空或过长".into());
    }
    match existing {
        Some(old) => {
            if id != old.id {
                return Err(format!(
                    "修订生成的 id（{id}）与原应用（{}）不一致，已拒绝",
                    old.id
                ));
            }
        }
        None => {
            if builtin_ids.iter().any(|b| b == &id) {
                return Err(format!("app id「{id}」与内置 APP 冲突，请换个描述重试"));
            }
        }
    }
    let raw_perms: Vec<String> = v
        .get("permissions")
        .and_then(|p| p.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| normalize_permission(s)))
                .collect()
        })
        .unwrap_or_default();
    let mut permissions: Vec<String> = Vec::new();
    for p in raw_perms {
        if !GENERATED_APP_PERMISSIONS.contains(&p.as_str()) {
            return Err(format!(
                "生成的应用声明了不允许的权限「{p}」（AI 应用只能声明 {}）",
                GENERATED_APP_PERMISSIONS.join("/")
            ));
        }
        if !permissions.contains(&p) {
            permissions.push(p);
        }
    }
    if permissions.is_empty() {
        permissions.push("data.collections".to_string());
    }
    validate_generated_html(&html)?;
    let color = get("color");
    let color = if color.len() == 7
        && color.starts_with('#')
        && color[1..].chars().all(|c| c.is_ascii_hexdigit())
    {
        color
    } else {
        "#1a73e8".to_string()
    };
    let icon = get("icon");
    let manifest = AppManifest {
        id,
        name,
        version: existing
            .map(|old| bump_version(&old.version))
            .unwrap_or_else(|| "0.1.0".to_string()),
        description: get("description").chars().take(120).collect(),
        entry: "index.html".to_string(),
        permissions,
        icon: if icon.is_empty() || icon.chars().count() > 4 {
            "🧩".to_string()
        } else {
            icon
        },
        color,
        fetch_hosts: Vec::new(),
        schedules: Vec::new(),
        static_app: true,
        source: "ai".to_string(),
        origin: String::new(),
        require_auth: false,
        ai_profiles: Vec::new(),
        public_functions: Vec::new(),
    };
    Ok((manifest, html))
}

fn parse_model_json(content: &str) -> Result<serde_json::Value, String> {
    let trimmed = content.trim();
    let candidate = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|s| s.trim_end_matches("```").trim())
        .unwrap_or(trimmed);
    serde_json::from_str(candidate)
        .or_else(|_| {
            let start = candidate.find('{');
            let end = candidate.rfind('}');
            match (start, end) {
                (Some(s), Some(e)) if e > s => serde_json::from_str(&candidate[s..=e]),
                _ => Err(serde_json::Error::io(std::io::Error::other("no json"))),
            }
        })
        .map_err(|_| "AI 返回的内容不是合法的 APP JSON，未生成".to_string())
}

/// POST /api/apps/generate — master only. Generates a draft and
/// returns its preview info; nothing enters the registry until
/// install is confirmed.
pub(crate) async fn generate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<AppGenerateRequest>,
) -> Result<Json<AppDraftInfo>, (StatusCode, Json<ApiError>)> {
    let prompt = req.prompt.trim().to_string();
    if prompt.is_empty() || prompt.chars().count() > 2000 {
        return Err(err(StatusCode::BAD_REQUEST, "需求描述为空或过长"));
    }
    let Some(cfg) = load_ai_config(&state.data_dir) else {
        return Err(err(StatusCode::SERVICE_UNAVAILABLE, AI_NOT_CONFIGURED));
    };
    // Revise target must be an installed user/AI app.
    let (existing, current_html) = match &req.revise_app_id {
        Some(app_id) => {
            let dir = user_apps_dir(&state).join(app_id);
            let manifest = scan_manifests(&user_apps_dir(&state))
                .into_iter()
                .find(|m| &m.id == app_id)
                .ok_or_else(|| {
                    err(
                        StatusCode::NOT_FOUND,
                        "只能修订已保存的 AI/用户 APP（内置 APP 不可改）",
                    )
                })?;
            let html = std::fs::read_to_string(dir.join("index.html")).unwrap_or_default();
            (Some(manifest), html)
        }
        None => (None, String::new()),
    };
    let (system, user) = match &existing {
        Some(old) => (
            REVISE_SYSTEM_PROMPT,
            format!(
                "原应用：id={}，名称={}，版本={}\n原 index.html：\n{}\n\n修订需求：{}",
                old.id, old.name, old.version, current_html, prompt
            ),
        ),
        None => (GENERATE_SYSTEM_PROMPT, format!("用户需求：{prompt}")),
    };
    let payload = serde_json::json!({
        "model": cfg.model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
        "temperature": 0.3,
        "max_tokens": 8192,
        "stream": false,
    });
    let model = cfg.model.clone();
    let started = std::time::Instant::now();
    let up = tokio::task::spawn_blocking(move || ai_upstream(&cfg, &payload))
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("生成内部错误：{e}"),
            )
        })?
        .map_err(|(status, msg)| err(status, &msg))?;
    crate::ai::record_usage(
        &state,
        &crate::ai::UsageRecord {
            caller: &crate::ai::AiCaller::Master,
            profile: "default",
            model: &model,
            stream: false,
            ok: true,
            error: "",
            usage: up.usage.unwrap_or(crate::ai::TokenUsage {
                prompt: crate::ai::estimate_tokens(&format!("{system}\n{user}")),
                completion: crate::ai::estimate_tokens(&up.content),
                from_upstream: false,
            }),
            latency_ms: started.elapsed().as_millis() as i64,
        },
    );
    let content = up.content;
    let value = parse_model_json(&content).map_err(|e| err(StatusCode::BAD_GATEWAY, &e))?;
    let builtin_ids: Vec<String> = scan_manifests(&state.apps_dir)
        .into_iter()
        .map(|m| m.id)
        .collect();
    let (manifest, html) = validate_generated(&value, &builtin_ids, existing.as_ref())
        .map_err(|e| err(StatusCode::BAD_GATEWAY, &e))?;
    // New app whose id already exists in the user area: refuse
    // rather than silently overwrite (revise is the explicit path).
    if existing.is_none()
        && scan_manifests(&user_apps_dir(&state))
            .iter()
            .any(|m| m.id == manifest.id)
    {
        return Err(err(
            StatusCode::CONFLICT,
            &format!(
                "已有一个叫「{}」的应用（{}），请打开它后说「改一下…」修订，或换个需求描述",
                manifest.name, manifest.id
            ),
        ));
    }
    let draft_id = format!("draft-{}-{}", unix_millis(), random_hex(4));
    let dir = drafts_dir(&state).join(&draft_id);
    std::fs::create_dir_all(&dir)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let manifest_json = serde_json::to_string_pretty(&manifest).unwrap_or_default();
    std::fs::write(dir.join("manifest.json"), manifest_json)
        .and_then(|_| std::fs::write(dir.join("index.html"), &html))
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(AppDraftInfo {
        preview_url: app_origin_url_for(&state, &draft_id, &headers),
        draft_id,
        app_id: manifest.id,
        name: manifest.name,
        description: manifest.description,
        version: manifest.version,
        icon: manifest.icon,
        color: manifest.color,
        permissions: manifest.permissions,
        revise: existing.is_some(),
    }))
}

/// GET /apps-preview/{draft_id}/ — sandboxed preview of a draft.
/// The capability token is scoped to the app's project, so data
/// entered in preview is the installed app's data.
pub(crate) async fn preview(
    State(state): State<AppState>,
    Path(draft_id): Path<String>,
) -> Result<Response, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(&draft_id) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid draft id"));
    }
    let dir = drafts_dir(&state).join(&draft_id);
    let manifest: AppManifest = std::fs::read_to_string(dir.join("manifest.json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "草稿不存在或已保存/放弃"))?;
    let html = std::fs::read_to_string(dir.join("index.html"))
        .map_err(|_| err(StatusCode::NOT_FOUND, "草稿不存在或已保存/放弃"))?;
    let html = if state.auth.enabled {
        let token = app_token(&state.auth.master_token, &manifest);
        let perms: Vec<String> = manifest
            .permissions
            .iter()
            .map(|p| normalize_permission(p))
            .collect();
        let inject = format!(
            "<script>window.__JM_APP__={{appId:{:?},project:{:?},token:{:?},permissions:{:?}}};</script>",
            manifest.id, manifest.id, token, perms
        );
        match html.rfind("</head>") {
            Some(i) => format!("{}{}{}", &html[..i], inject, &html[i..]),
            None => format!("{inject}{html}"),
        }
    } else {
        html
    };
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("content-security-policy", AI_APP_CSP)
        .body(Body::from(html))
        .expect("response"))
}

pub(crate) fn copy_dir(src: &FsPath, dst: &FsPath) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

/// POST /api/apps/drafts/{draft_id}/install — master only. Moves
/// the draft into `<data-dir>/apps/<id>/`; a previous version is
/// backed up first so rollback always has somewhere to go.
pub(crate) async fn install(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(draft_id): Path<String>,
) -> Result<Json<AppInstallResponse>, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(&draft_id) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid draft id"));
    }
    let draft_dir = drafts_dir(&state).join(&draft_id);
    let manifest: AppManifest = std::fs::read_to_string(draft_dir.join("manifest.json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "草稿不存在或已保存/放弃"))?;
    // Re-validate at install time: the draft dir is on disk and
    // could have been edited between preview and confirmation.
    let html = std::fs::read_to_string(draft_dir.join("index.html"))
        .map_err(|_| err(StatusCode::NOT_FOUND, "草稿不存在或已保存/放弃"))?;
    let builtin_ids: Vec<String> = scan_manifests(&state.apps_dir)
        .into_iter()
        .map(|m| m.id)
        .collect();
    if builtin_ids.iter().any(|b| b == &manifest.id) {
        return Err(err(StatusCode::CONFLICT, "app id 与内置 APP 冲突"));
    }
    for p in &manifest.permissions {
        if !GENERATED_APP_PERMISSIONS.contains(&normalize_permission(p).as_str()) {
            return Err(err(
                StatusCode::FORBIDDEN,
                &format!("草稿声明了不允许的权限「{p}」，拒绝安装"),
            ));
        }
    }
    validate_generated_html(&html).map_err(|e| err(StatusCode::BAD_REQUEST, &e))?;

    let backup_available = install_package(&state, &manifest, &html)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
    crate::logs::emit(
        &state,
        "info",
        "app",
        Some(&manifest.id),
        format!("安装生成 APP {} v{}", manifest.id, manifest.version),
        serde_json::json!({ "source": manifest.source, "backup_available": backup_available }),
    );
    let _ = std::fs::remove_dir_all(&draft_dir);
    Ok(Json(AppInstallResponse {
        app: app_info(&state, &manifest, &headers),
        backup_available,
    }))
}

/// Install a validated single-file app package into the user apps
/// area, backing up any previous version first (rollback chain),
/// and record the user's confirmation as approval of exactly the
/// declared permission set. Shared by AI-draft install and MCP
/// submission approval — both are user-confirmed in the shell.
/// Returns whether a previous version was backed up.
pub(crate) fn install_package(
    state: &AppState,
    manifest: &AppManifest,
    html: &str,
) -> Result<bool, String> {
    let target = user_apps_dir(state).join(&manifest.id);
    let mut backup_available = false;
    if target.join("manifest.json").is_file() {
        let old_version = scan_manifests(&user_apps_dir(state))
            .into_iter()
            .find(|m| m.id == manifest.id)
            .map(|m| m.version)
            .unwrap_or_else(|| "0.0.0".to_string());
        let backup = backups_dir(state)
            .join(&manifest.id)
            .join(format!("v{old_version}-{}", unix_millis()));
        copy_dir(&target, &backup).map_err(|e| e.to_string())?;
        backup_available = true;
        std::fs::remove_dir_all(&target).map_err(|e| e.to_string())?;
    }
    std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
    std::fs::write(
        target.join("manifest.json"),
        serde_json::to_string_pretty(manifest).unwrap_or_default(),
    )
    .and_then(|_| std::fs::write(target.join("index.html"), html))
    .map_err(|e| e.to_string())?;
    record_approval(state, &manifest.id, &declared_permissions(manifest));
    invalidate_registry(state);
    crate::tasks::sync_manifest_jobs(state);
    Ok(backup_available)
}

/// DELETE /api/apps/drafts/{draft_id} — master only.
pub(crate) async fn discard(
    State(state): State<AppState>,
    Path(draft_id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(&draft_id) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid draft id"));
    }
    let _ = std::fs::remove_dir_all(drafts_dir(&state).join(&draft_id));
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/apps/{app_id}/rollback — master only. Swaps the
/// installed version with the newest backup (so rolling back
/// twice returns to where you started). App data is untouched:
/// it lives in the project database, not the app package.
pub(crate) async fn rollback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(app_id): Path<String>,
) -> Result<Json<AppInstallResponse>, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(&app_id) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid app id"));
    }
    let target = user_apps_dir(&state).join(&app_id);
    if !target.join("manifest.json").is_file() {
        return Err(err(
            StatusCode::NOT_FOUND,
            "该 APP 不在用户 APP 区，无法回滚",
        ));
    }
    let backup_root = backups_dir(&state).join(&app_id);
    let mut backups: Vec<PathBuf> = std::fs::read_dir(&backup_root)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.join("manifest.json").is_file())
                .collect()
        })
        .unwrap_or_default();
    backups.sort();
    let Some(newest) = backups.pop() else {
        return Err(err(StatusCode::NOT_FOUND, "没有可回滚的备份版本"));
    };
    // Swap: current -> new backup slot, newest backup -> installed.
    let current_version = scan_manifests(&user_apps_dir(&state))
        .into_iter()
        .find(|m| m.id == app_id)
        .map(|m| m.version)
        .unwrap_or_else(|| "0.0.0".to_string());
    let stash = backup_root.join(format!("v{current_version}-{}", unix_millis()));
    copy_dir(&target, &stash)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    std::fs::remove_dir_all(&target)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    copy_dir(&newest, &target)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let _ = std::fs::remove_dir_all(&newest);
    invalidate_registry(&state);
    crate::logs::emit(
        &state,
        "warn",
        "app",
        Some(&app_id),
        format!("回滚 APP {app_id} 到备份版本"),
        serde_json::json!({}),
    );
    let manifest = scan_manifests(&user_apps_dir(&state))
        .into_iter()
        .find(|m| m.id == app_id)
        .ok_or_else(|| err(StatusCode::INTERNAL_SERVER_ERROR, "回滚后注册表读取失败"))?;
    Ok(Json(AppInstallResponse {
        app: app_info(&state, &manifest, &headers),
        backup_available: true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good_html() -> String {
        "<!doctype html><html><head><title>CRM</title></head><body>\
         <script>var app=window.__JM_APP__;\
         fetch('/api/projects/'+app.project+'/collections/customers',\
         {headers:{authorization:'Bearer '+app.token}});</script></body></html>"
            .to_string()
    }

    fn generated(id: &str, perms: serde_json::Value, html: String) -> serde_json::Value {
        serde_json::json!({
            "id": id, "name": "客户管理", "description": "d",
            "icon": "🤝", "color": "#1a73e8",
            "permissions": perms, "html": html,
        })
    }

    #[test]
    fn generated_app_validation() {
        let builtins = vec!["bitable".to_string(), "notes".to_string()];
        let (m, _) = validate_generated(
            &generated("crm", serde_json::json!(["data.collections"]), good_html()),
            &builtins,
            None,
        )
        .unwrap();
        assert_eq!(m.version, "0.1.0");
        assert_eq!(m.source, "ai");
        assert!(m.static_app);
        // Builtin collision, bad id, forbidden permission, external
        // resource, eval, localStorage: all refused.
        for bad in [
            generated(
                "notes",
                serde_json::json!(["data.collections"]),
                good_html(),
            ),
            generated(
                "../etc",
                serde_json::json!(["data.collections"]),
                good_html(),
            ),
            generated("CRM", serde_json::json!(["data.collections"]), good_html()),
            generated("crm", serde_json::json!(["functions"]), good_html()),
            generated("crm", serde_json::json!(["tasks"]), good_html()),
            generated("crm", serde_json::json!(["root"]), good_html()),
            generated(
                "crm",
                serde_json::json!(["data.collections"]),
                good_html().replace(
                    "</body>",
                    "<script src=\"https://evil.example/x.js\"></script></body>",
                ),
            ),
            generated(
                "crm",
                serde_json::json!(["data.collections"]),
                good_html().replace("</body>", "<script>eval('1')</script></body>"),
            ),
            generated(
                "crm",
                serde_json::json!(["data.collections"]),
                good_html().replace(
                    "</body>",
                    "<script>localStorage.setItem('a','b')</script></body>",
                ),
            ),
            generated(
                "crm",
                serde_json::json!(["data.collections"]),
                "<html><body>hi</body></html>".into(),
            ),
        ] {
            assert!(
                validate_generated(&bad, &builtins, None).is_err(),
                "should reject {bad}"
            );
        }
    }

    #[test]
    fn revise_keeps_id_and_bumps_version() {
        let old = AppManifest {
            id: "crm".into(),
            name: "客户管理".into(),
            version: "0.1.0".into(),
            description: String::new(),
            entry: "index.html".into(),
            permissions: vec!["data.collections".into()],
            icon: String::new(),
            color: String::new(),
            fetch_hosts: Vec::new(),
            schedules: Vec::new(),
            static_app: true,
            source: "ai".into(),
            origin: String::new(),
            require_auth: false,
            ai_profiles: Vec::new(),
            public_functions: Vec::new(),
        };
        let (m, _) = validate_generated(
            &generated("crm", serde_json::json!(["data.collections"]), good_html()),
            &[],
            Some(&old),
        )
        .unwrap();
        assert_eq!(m.version, "0.1.1");
        // Id change on revise is refused (data would be orphaned).
        assert!(
            validate_generated(
                &generated("crm2", serde_json::json!(["data.collections"]), good_html()),
                &[],
                Some(&old),
            )
            .is_err()
        );
        assert_eq!(bump_version("1.2.9"), "1.2.10");
        assert_eq!(bump_version("weird"), "0.1.1");
    }
}
