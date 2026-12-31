//! jm-contracts: protocol and shared types for jmspace.
//!
//! No business logic lives here. `jm-daemon`, `jm-shell` and
//! `jm-headless` all depend on this crate and never on each other,
//! so the daemon can be deployed standalone on a server and the
//! shell can connect to a local or remote daemon over HTTP/WS.

use serde::{Deserialize, Serialize};

/// Wire protocol version for bridge commands and the daemon API.
pub const PROTOCOL_VERSION: u32 = 1;

/// Default per-user data directory (platform convention), used by
/// both the daemon (standalone) and the shell (when spawning the
/// daemon) unless `--data-dir` / `JM_DATA_DIR` overrides it:
/// macOS `~/Library/Application Support/jmspace`,
/// Windows `%APPDATA%\jmspace`,
/// Linux `$XDG_DATA_HOME/jmspace` or `~/.local/share/jmspace`.
/// Falls back to `./jm-data` when no home directory is known.
pub fn default_data_dir() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("JM_DATA_DIR") {
        if !p.trim().is_empty() {
            return std::path::PathBuf::from(p);
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(home) = std::env::var("HOME") {
        return std::path::PathBuf::from(home)
            .join("Library/Application Support/jmspace");
    }
    #[cfg(windows)]
    if let Ok(appdata) = std::env::var("APPDATA") {
        return std::path::PathBuf::from(appdata).join("jmspace");
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.trim().is_empty() {
                return std::path::PathBuf::from(xdg).join("jmspace");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            return std::path::PathBuf::from(home).join(".local/share/jmspace");
        }
    }
    std::path::PathBuf::from("jm-data")
}

// ---------------------------------------------------------------------------
// App manifest (apps/<id>/manifest.json, later installed app packages)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppManifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// Entry page served by the daemon/shell, e.g. "index.html".
    #[serde(default)]
    pub entry: String,
    /// Capability permissions requested at install time,
    /// e.g. ["data.kv", "data.collections", "files", "ai.chat",
    /// "functions"] ("functions" enables apps/<id>/functions/*.js
    /// backend routes; the functions themselves still need the
    /// data/ai permissions for the capability APIs they call).
    /// The daemon re-checks these on every data API call against the
    /// app's capability token.
    #[serde(default)]
    pub permissions: Vec<String>,
    /// Launcher icon (emoji or short glyph); optional.
    #[serde(default)]
    pub icon: String,
    /// Launcher accent color (CSS color); optional.
    #[serde(default)]
    pub color: String,
    /// Hostnames the app's backend functions may fetch
    /// (`base.fetch` in `functions/*.js`) and crawl jobs may target.
    /// Exact host match, optionally with port ("api.example.com",
    /// "127.0.0.1:9000"). Empty = no outbound network from
    /// functions/crawl jobs.
    #[serde(default)]
    pub fetch_hosts: Vec<String>,
    /// Scheduled jobs declared by the app. The daemon syncs these
    /// into its job store idempotently (keyed by app id + name) and
    /// re-checks the `tasks` permission (plus `functions` for
    /// function jobs) on every run. Removing a declaration deletes
    /// the synced job on the next sync.
    #[serde(default)]
    pub schedules: Vec<ManifestSchedule>,
    /// Zero-build static app: the app directory itself is the web
    /// root (index.html at apps/<id>/), no dist/ build step. The
    /// daemon serves it directly and reports it as built. Apps
    /// without this flag are served from apps/<id>/dist/ only.
    #[serde(default, rename = "static")]
    pub static_app: bool,
    /// Where the app came from: "" / "builtin" (shipped in the repo
    /// apps dir), "user" (installed into the data dir), "ai"
    /// (AI-generated, saved after user confirmation). AI apps are
    /// served with a restrictive CSP and may be revised/rolled back.
    #[serde(default)]
    pub source: String,
}

/// One manifest-declared scheduled job. Exactly one of `cron`
/// (standard 5-field expression, evaluated in UTC) or
/// `interval_secs` must be set.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManifestSchedule {
    /// Stable name within the app; also the sync key.
    pub name: String,
    /// "function" (default) or "crawl".
    #[serde(default = "default_job_kind")]
    pub kind: String,
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub interval_secs: Option<u64>,
    /// Kind-specific parameters. Function jobs:
    /// `{"function": "<base.schedule handler name>", "payload": ...}`.
    /// Crawl jobs: `{"url": ..., "collection": ..., ...}`.
    #[serde(default)]
    pub params: serde_json::Value,
}

fn default_job_kind() -> String {
    "function".to_string()
}

/// Canonical capability permission names. Legacy short names from
/// early manifests ("kv") normalize to the canonical form.
pub fn normalize_permission(p: &str) -> String {
    match p.trim() {
        "kv" => "data.kv".to_string(),
        "collections" => "data.collections".to_string(),
        "ai" => "ai.chat".to_string(),
        other => other.to_string(),
    }
}

/// Does a manifest permission set grant `required` (canonical name)?
pub fn permission_granted(permissions: &[String], required: &str) -> bool {
    permissions
        .iter()
        .any(|p| normalize_permission(p) == required)
}

/// Every capability permission the base knows. Manifests may only
/// declare names from this list (legacy aliases normalize first).
pub const KNOWN_PERMISSIONS: &[&str] = &[
    "data.kv",
    "data.collections",
    "files",
    "ai.chat",
    "functions",
    "tasks",
];

/// Permissions an AI-generated app may declare. Generated apps are
/// frontend-only: no backend functions, no scheduled tasks, so a
/// generated package can never gain code execution in the daemon.
pub const GENERATED_APP_PERMISSIONS: &[&str] = &["data.kv", "data.collections", "files", "ai.chat"];

/// One entry of the daemon's app registry (`GET /api/apps`): a
/// manifest found under the apps dir plus whether its frontend has
/// been built (`dist/index.html` present).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub entry: String,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub color: String,
    /// Frontend built and servable at `entry_url`.
    pub built: bool,
    /// Absolute per-app origin URL the daemon serves the app from,
    /// e.g. `http://bitable.localhost:8787/`. Each app gets its
    /// own origin so apps cannot read each other's injected
    /// capability token or storage.
    pub entry_url: String,
    /// Manifest source: "builtin" | "user" | "ai".
    #[serde(default)]
    pub source: String,
    /// Hosts backend functions/crawl jobs may reach (approval UI
    /// shows these alongside permissions).
    #[serde(default)]
    pub fetch_hosts: Vec<String>,
    /// Permissions the user has approved (builtin apps: all
    /// declared). The capability token is derived from this set
    /// and the daemon re-checks against it, so permissions added
    /// by a new version stay denied until re-approved.
    #[serde(default)]
    pub approved_permissions: Vec<String>,
    /// Declared but not yet approved permissions.
    #[serde(default)]
    pub pending_permissions: Vec<String>,
    /// "approved" | "partial" | "pending".
    #[serde(default)]
    pub approval_state: String,
}

/// `POST /api/apps/import` (master only): install a user app from
/// a local directory or .zip package on the daemon host. The app
/// lands in the user apps area unapproved; its declared
/// permissions take effect only after `approve`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppImportRequest {
    pub path: String,
}

/// `POST /api/apps/{app_id}/approve` (master only). Without
/// `permissions`, approves everything the manifest declares.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AppApproveRequest {
    #[serde(default)]
    pub permissions: Option<Vec<String>>,
}

/// `POST /api/apps/{app_id}/uninstall` (master only). Removes a
/// user/AI app package; project data is kept unless
/// `delete_data` is set.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AppUninstallRequest {
    #[serde(default)]
    pub delete_data: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppRegistryResponse {
    pub apps: Vec<AppInfo>,
}

// ---------------------------------------------------------------------------
// Shell bridge protocol v1 (JS -> Rust commands, state snapshots down)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BridgeCommand {
    Ready,
    Navigate {
        input: String,
    },
    Back,
    Forward,
    Reload,
    NewTab {
        url: Option<String>,
    },
    CloseTab {
        id: u64,
    },
    ActivateTab {
        id: u64,
    },
    ToggleSidebar,
    OpenApp {
        app: String,
    },
    /// Run one Agent tool against the active content tab. Only the
    /// sidebar (a trusted base:// page) sends this; the shell
    /// executes it over in-process CDP and pushes the result back
    /// into the sidebar. Web pages cannot send bridge commands.
    AgentTool {
        call: AgentToolCall,
    },
    /// Free-text instruction from the sidebar input. Known phrasings
    /// are parsed deterministically (see `parse_agent_instruction`)
    /// without a model call; anything else goes through the daemon
    /// AI gateway, which must produce the same `AgentToolCall` shape
    /// (strictly validated by `validate_agent_tool_call`).
    AgentInstruction {
        text: String,
    },
    /// Ask the AI to generate a new app (or revise an AI app when
    /// `revise_app_id` is set). The shell calls the daemon's
    /// master-only generate endpoint, opens the draft preview in a
    /// new tab, and reports back into the sidebar. Nothing is
    /// saved until the user confirms with AgentInstallDraft.
    AgentCreateApp {
        prompt: String,
        #[serde(default)]
        revise_app_id: Option<String>,
    },
    /// Confirm a generated draft: install it into the user apps
    /// area (backing up the previous version on revise).
    AgentInstallDraft {
        draft_id: String,
    },
    /// Discard a generated draft without saving.
    AgentDiscardDraft {
        draft_id: String,
    },
    /// Roll an AI app back to its newest backed-up version.
    AgentRollbackApp {
        app_id: String,
    },
    /// Install a user app from a local directory/.zip path (the
    /// launcher import entry). Lands unapproved; the launcher
    /// then shows the permission approval dialog.
    InstallApp {
        path: String,
    },
    /// Approve an app's declared permissions (launcher dialog).
    ApproveApp {
        app: String,
    },
    /// Uninstall a user/AI app, optionally deleting its data.
    UninstallApp {
        app: String,
        #[serde(default)]
        delete_data: bool,
    },
    /// Save AI gateway model config from the launcher settings
    /// form. The shell forwards it to the daemon's master-only
    /// `POST /api/ai/config`; the key is written to
    /// `<data-dir>/ai.json` (0600) and never echoed back to any
    /// page. Empty `api_key` keeps the previously saved key.
    SaveAiConfig {
        base_url: String,
        model: String,
        #[serde(default)]
        api_key: String,
    },
    /// Settings page: probe the AI gateway with one minimal chat
    /// request (host-side, master token) and report ok/error back
    /// into the settings page. Proves config + upstream + key in
    /// one shot without exposing any of them to the page.
    TestAiConfig,
    /// Settings page asks for a fresh snapshot (daemon status, AI
    /// config, app registry, all jobs). Host pushes it via
    /// `window.__baseSettingsOnState`.
    RefreshSettings,
    /// Settings MCP section: enable/disable external-AI MCP access
    /// (daemon master-only `POST /api/mcp/config`). Default off;
    /// while off the daemon refuses every MCP tool call.
    SetMcpEnabled {
        enabled: bool,
    },
    /// Settings MCP section: approve or reject one pending MCP
    /// item (app submission / data write / task creation). Only
    /// approval makes it take effect.
    McpPendingDecision {
        id: String,
        approve: bool,
    },
    /// Playground page selected a target project. Host resolves
    /// the project's capability token (daemon master endpoint)
    /// and keeps it host-side; the page only learns the project
    /// name + approved permission set via
    /// `window.__basePlaygroundOnState`.
    PlaygroundSelect {
        project: String,
    },
    /// One Playground API call, proxied by the host with the
    /// selected project's capability token. The page never holds
    /// any token (master or capability): base:// pages cannot
    /// fetch the daemon cross-origin (no CORS), and keeping the
    /// token host-side means user code in the editor cannot
    /// exfiltrate it. `path` must be `/health`, `/api/ai/...` or
    /// `/api/projects/{project}/...` (host-enforced), so a
    /// playground script can only touch its selected project.
    /// Result is pushed via `window.__basePlaygroundOnResponse`
    /// with the same `id`.
    PlaygroundRequest {
        id: u64,
        project: String,
        method: String,
        path: String,
        #[serde(default)]
        body: Option<serde_json::Value>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TabState {
    pub id: u64,
    pub title: String,
    pub url: String,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShellState {
    pub tabs: Vec<TabState>,
    pub active_id: u64,
    pub sidebar_visible: bool,
}

// ---------------------------------------------------------------------------
// Agent tools (sidebar / future LLM + MCP share this shape)
// ---------------------------------------------------------------------------

/// One Agent tool invocation. The deterministic instruction parser
/// produces these today; the LLM gateway (slice 3) and an MCP
/// server will produce/consume the exact same type.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case")]
pub enum AgentToolCall {
    /// Visible page text (title, url, innerText excerpt).
    ExtractText,
    /// All links: [{text, href}].
    ExtractLinks,
    /// HTML tables as structured rows: {tables: [{rows: [[cell]]}]}.
    ExtractTable,
    /// PNG screenshot of the active tab viewport (data URL result).
    Screenshot,
    /// Highlight + click an element, by CSS selector or visible text.
    Click {
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        text: Option<String>,
    },
    /// Fill an input/textarea matched by CSS selector.
    Fill { selector: String, value: String },
    /// Persist extracted rows/text as a new bitable base document.
    /// Executed by the shell over the daemon collections API; the
    /// master token never enters any page.
    SaveToBitable {
        title: String,
        #[serde(default)]
        source_url: String,
        /// Structured rows (first row = header) when saving a table.
        #[serde(default)]
        rows: Vec<Vec<String>>,
        /// Plain text when saving extracted text/links.
        #[serde(default)]
        text: String,
    },
}

impl AgentToolCall {
    pub fn name(&self) -> &'static str {
        match self {
            AgentToolCall::ExtractText => "extract_text",
            AgentToolCall::ExtractLinks => "extract_links",
            AgentToolCall::ExtractTable => "extract_table",
            AgentToolCall::Screenshot => "screenshot",
            AgentToolCall::Click { .. } => "click",
            AgentToolCall::Fill { .. } => "fill",
            AgentToolCall::SaveToBitable { .. } => "save_to_bitable",
        }
    }
}

impl AgentToolCall {
    /// Write tools change page/app state; the sidebar shows what
    /// will happen and asks for confirmation before running them
    /// when they come from a free-text instruction.
    pub fn is_write(&self) -> bool {
        matches!(
            self,
            AgentToolCall::Click { .. }
                | AgentToolCall::Fill { .. }
                | AgentToolCall::SaveToBitable { .. }
        )
    }

    /// Human-readable one-liner for the confirmation prompt / log.
    pub fn describe(&self) -> String {
        match self {
            AgentToolCall::ExtractText => "提取当前页文本".into(),
            AgentToolCall::ExtractLinks => "提取当前页链接".into(),
            AgentToolCall::ExtractTable => "提取当前页表格".into(),
            AgentToolCall::Screenshot => "截取当前页截图".into(),
            AgentToolCall::Click { selector, text } => match (selector, text) {
                (Some(s), _) => format!("点击元素（选择器 {s}）"),
                (_, Some(t)) => format!("点击「{t}」"),
                _ => "点击元素".into(),
            },
            AgentToolCall::Fill { selector, value } => {
                format!("填写 {selector} 为「{value}」")
            }
            AgentToolCall::SaveToBitable {
                title, rows, text, ..
            } => {
                if rows.is_empty() {
                    format!(
                        "把提取文本存入多维表格「{title}」（{} 字）",
                        text.chars().count()
                    )
                } else {
                    format!("把 {} 行数据存入多维表格「{title}」", rows.len())
                }
            }
        }
    }
}

/// Strict validation of an untrusted tool-call JSON value (LLM
/// output). Unknown tools, unknown fields, wrong types, empty
/// required values and oversized payloads are all rejected; the
/// caller must not execute anything on Err.
pub fn validate_agent_tool_call(v: &serde_json::Value) -> Result<AgentToolCall, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| "工具调用必须是 JSON 对象".to_string())?;
    let tool = obj
        .get("tool")
        .and_then(|t| t.as_str())
        .ok_or_else(|| "缺少 tool 字段".to_string())?;
    let allowed: &[&str] = match tool {
        "extract_text" | "extract_links" | "extract_table" | "screenshot" => &["tool"],
        "click" => &["tool", "selector", "text"],
        "fill" => &["tool", "selector", "value"],
        "save_to_bitable" => &["tool", "title", "source_url", "rows", "text"],
        other => return Err(format!("未知工具「{other}」")),
    };
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("工具 {tool} 不接受字段「{key}」"));
        }
    }
    let opt_str = |key: &str, max: usize| -> Result<Option<String>, String> {
        match obj.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(s)) => {
                if s.chars().count() > max {
                    Err(format!("字段 {key} 过长"))
                } else {
                    Ok(Some(s.clone()))
                }
            }
            Some(_) => Err(format!("字段 {key} 必须是字符串")),
        }
    };
    let req_str = |key: &str, max: usize| -> Result<String, String> {
        opt_str(key, max)?
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("字段 {key} 不能为空"))
    };
    match tool {
        "extract_text" => Ok(AgentToolCall::ExtractText),
        "extract_links" => Ok(AgentToolCall::ExtractLinks),
        "extract_table" => Ok(AgentToolCall::ExtractTable),
        "screenshot" => Ok(AgentToolCall::Screenshot),
        "click" => {
            let selector = opt_str("selector", 500)?.filter(|s| !s.trim().is_empty());
            let text = opt_str("text", 200)?.filter(|s| !s.trim().is_empty());
            if selector.is_none() && text.is_none() {
                return Err("click 需要 selector 或 text".into());
            }
            Ok(AgentToolCall::Click { selector, text })
        }
        "fill" => {
            if !obj.contains_key("value") {
                return Err("字段 value 不能为空".into());
            }
            Ok(AgentToolCall::Fill {
                selector: req_str("selector", 500)?,
                value: opt_str("value", 2000)?.unwrap_or_default(),
            })
        }
        "save_to_bitable" => {
            let rows = match obj.get("rows") {
                None | Some(serde_json::Value::Null) => Vec::new(),
                Some(serde_json::Value::Array(rows)) => {
                    if rows.len() > 1000 {
                        return Err("rows 行数过多".into());
                    }
                    let mut out = Vec::with_capacity(rows.len());
                    for row in rows {
                        let cells = row
                            .as_array()
                            .ok_or_else(|| "rows 每行必须是数组".to_string())?;
                        if cells.len() > 64 {
                            return Err("rows 列数过多".into());
                        }
                        let mut line = Vec::with_capacity(cells.len());
                        for cell in cells {
                            line.push(
                                cell.as_str()
                                    .ok_or_else(|| "rows 单元格必须是字符串".to_string())?
                                    .to_string(),
                            );
                        }
                        out.push(line);
                    }
                    out
                }
                Some(_) => return Err("rows 必须是数组".into()),
            };
            Ok(AgentToolCall::SaveToBitable {
                title: req_str("title", 200)?,
                source_url: opt_str("source_url", 2000)?.unwrap_or_default(),
                rows,
                text: opt_str("text", 50000)?.unwrap_or_default(),
            })
        }
        _ => unreachable!(),
    }
}

/// Result pushed back into the sidebar after a tool runs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentToolResult {
    pub tool: String,
    pub ok: bool,
    /// Tool-specific structured payload (see each variant above).
    #[serde(default)]
    pub data: serde_json::Value,
    #[serde(default)]
    pub error: String,
    /// Context the tool ran against (active tab at call time).
    #[serde(default)]
    pub tab_title: String,
    #[serde(default)]
    pub tab_url: String,
}

/// Instructions the deterministic parser understands; shown in the
/// sidebar when an instruction cannot be parsed.
pub const AGENT_SUPPORTED_INSTRUCTIONS: &[&str] = &[
    "提取文本",
    "提取链接",
    "提取表格",
    "截图",
    "点击 <元素文本>",
    "填写 <选择器> <值>",
    "存入多维表格（先提取表格/文本，再点保存按钮）",
    "帮我做一个 <应用>（AI 生成 APP，预览确认后保存）",
];

/// Deterministic instruction -> tool call parser (slice 2 stand-in
/// for the LLM). Returns None for anything unrecognized.
pub fn parse_agent_instruction(text: &str) -> Option<AgentToolCall> {
    let text = text.trim();
    match text {
        "提取文本" | "提取文字" | "extract text" => {
            return Some(AgentToolCall::ExtractText);
        }
        "提取链接" | "extract links" => return Some(AgentToolCall::ExtractLinks),
        "提取表格" | "extract table" => return Some(AgentToolCall::ExtractTable),
        "截图" | "screenshot" => return Some(AgentToolCall::Screenshot),
        _ => {}
    }
    if let Some(rest) = text.strip_prefix("点击") {
        let target = rest.trim();
        if !target.is_empty() {
            return Some(AgentToolCall::Click {
                selector: None,
                text: Some(target.to_string()),
            });
        }
    }
    if let Some(rest) = text.strip_prefix("填写") {
        let mut parts = rest.trim().splitn(2, char::is_whitespace);
        if let (Some(selector), Some(value)) = (parts.next(), parts.next()) {
            let value = value.trim();
            if !selector.is_empty() && !value.is_empty() {
                return Some(AgentToolCall::Fill {
                    selector: selector.to_string(),
                    value: value.to_string(),
                });
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// AI-generated apps (daemon master-only generate/install endpoints)
// ---------------------------------------------------------------------------

/// `POST /api/apps/generate` (master token only). With
/// `revise_app_id`, the model receives the current app source and
/// must keep its id + data shape; install then backs up the old
/// version before replacing it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppGenerateRequest {
    pub prompt: String,
    #[serde(default)]
    pub revise_app_id: Option<String>,
}

/// A generated-but-not-yet-saved app draft. The preview is served
/// sandboxed (restrictive CSP) with a capability token scoped to
/// the app's own project, so preview data lands in the same
/// project the installed app will use.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppDraftInfo {
    pub draft_id: String,
    pub app_id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    pub icon: String,
    pub color: String,
    pub permissions: Vec<String>,
    /// Absolute preview URL on the draft's own origin, e.g.
    /// "http://draft-….localhost:8787/".
    pub preview_url: String,
    /// True when this draft revises an installed AI app.
    pub revise: bool,
}

/// `POST /api/apps/drafts/{draft_id}/install` result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppInstallResponse {
    pub app: AppInfo,
    /// A previous version was backed up and can be rolled back.
    pub backup_available: bool,
}

// ---------------------------------------------------------------------------
// Daemon API types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    pub protocol: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KvPutRequest {
    pub value: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KvEntry {
    pub project: String,
    pub key: String,
    pub value: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KvListResponse {
    pub project: String,
    pub keys: Vec<String>,
}

/// Document collections: generic JSON documents grouped by collection
/// name inside a project. Apps map their domain objects onto these
/// (e.g. bitable stores one whole base document per record).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CollectionListResponse {
    pub project: String,
    pub collection: String,
    pub documents: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DocumentResponse {
    pub project: String,
    pub collection: String,
    pub id: String,
    pub document: serde_json::Value,
}

/// File upload: `data` is a data URL (`data:<mime>;base64,...`) or raw
/// base64. Files are stored under the project's data directory.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileUploadRequest {
    pub name: String,
    pub data: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileResponse {
    pub id: String,
    pub name: String,
    /// Same-origin path the file can be fetched from.
    pub url: String,
    pub size: u64,
    pub mime: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

// ---------------------------------------------------------------------------
// AI gateway (daemon-held model config; key never reaches pages)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AiChatMessage {
    /// "system" | "user" | "assistant"
    pub role: String,
    pub content: String,
}

/// `POST /api/ai/chat`. The model is chosen by daemon config, not
/// the caller, so an app cannot silently switch to a pricier model.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AiChatRequest {
    pub messages: Vec<AiChatMessage>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AiChatResponse {
    pub content: String,
    pub model: String,
}

/// `GET /api/ai/status`. Never contains the API key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AiStatusResponse {
    pub configured: bool,
    pub model: Option<String>,
    /// Origin only (scheme://host:port), no path or credentials.
    pub base_url_origin: Option<String>,
    pub has_api_key: bool,
    pub provider_hint: String,
}

/// `POST /api/ai/config` (master only, driven by the launcher
/// settings form via the shell). Empty `api_key` keeps the
/// previously saved key, so the form never needs it echoed back.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AiConfigRequest {
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key: String,
}

/// `GET/POST /api/ai/config` (master only). Carries the saved
/// base_url/model for form prefill; never the API key itself.
/// `env_override` is true when `JM_AI_*` env vars are set, in
/// which case they win over the saved file.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AiConfigResponse {
    pub configured: bool,
    pub base_url: String,
    pub model: String,
    pub has_api_key: bool,
    pub env_override: bool,
}

// ---------------------------------------------------------------------------
// Task engine: scheduled jobs + run history (daemon system store)
// ---------------------------------------------------------------------------

/// Job schedule: exactly one of `cron` (5-field, UTC) or
/// `interval_secs` (>= 1).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobSchedule {
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub interval_secs: Option<u64>,
}

/// `POST /api/projects/{project}/jobs`. Creating jobs requires the
/// `tasks` manifest permission (app token) or the master token.
/// Kinds: "function" runs a `base.schedule(name, handler)` handler
/// from the app's `functions/*.js`; "crawl" fetches a URL through
/// the headless layer and writes the extraction into a collection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobCreateRequest {
    pub name: String,
    pub kind: String,
    pub schedule: JobSchedule,
    #[serde(default)]
    pub params: serde_json::Value,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobInfo {
    pub id: String,
    pub project: String,
    pub name: String,
    pub kind: String,
    pub schedule: JobSchedule,
    pub params: serde_json::Value,
    pub enabled: bool,
    /// "api" (created via REST) or "manifest" (synced declaration).
    pub source: String,
    /// Unix seconds; null when disabled.
    pub next_run_at: Option<i64>,
    pub last_run_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobListResponse {
    pub project: String,
    pub jobs: Vec<JobInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobRunInfo {
    pub id: String,
    pub job_id: String,
    pub project: String,
    /// "schedule" or "manual".
    pub trigger: String,
    /// "running" | "succeeded" | "failed".
    pub status: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub log: Vec<String>,
    /// Kind-specific result summary (null while running/on failure).
    pub result: serde_json::Value,
    pub error: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobRunListResponse {
    pub project: String,
    pub job_id: String,
    pub runs: Vec<JobRunInfo>,
}

/// Sandbox project id for the Playground (base://playground).
/// Not an installed app: the daemon synthesizes a manifest for it
/// with the full data permission set, so playground scripts can
/// exercise KV/collections/files/AI/tasks without touching any
/// real app's data. Selecting a real app's project instead uses
/// that app's approved permissions only.
pub const PLAYGROUND_PROJECT: &str = "playground";

/// Permissions granted to the playground sandbox project. No
/// `functions`: there is no functions/ code behind it; calling
/// `/fn/...` requires selecting the app that owns the functions.
pub const PLAYGROUND_PERMISSIONS: &[&str] =
    &["data.kv", "data.collections", "files", "ai.chat", "tasks"];

/// `POST /api/playground/token` (master only): resolve the
/// capability token + approved permissions for one project
/// (the playground sandbox or an installed app). The shell host
/// calls this and keeps the token in its own process; pages
/// never see it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaygroundTokenRequest {
    pub project: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaygroundTokenResponse {
    pub project: String,
    pub token: String,
    pub permissions: Vec<String>,
    /// True when `project` is a real installed app (its data is
    /// live), false for the playground sandbox.
    pub is_app: bool,
}

/// Project ids become file names (one SQLite file per project),
/// so keep them to a conservative charset.
pub fn valid_project_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_id_charset() {
        assert!(valid_project_id("crm-2026_a"));
        assert!(!valid_project_id("../etc"));
        assert!(!valid_project_id(""));
        assert!(!valid_project_id("a/b"));
    }

    #[test]
    fn permission_normalization() {
        assert!(permission_granted(&["kv".into()], "data.kv"));
        assert!(permission_granted(
            &["data.collections".into(), "files".into()],
            "files"
        ));
        assert!(!permission_granted(&["files".into()], "data.kv"));
    }

    #[test]
    fn agent_instruction_parser() {
        assert!(matches!(
            parse_agent_instruction("提取表格"),
            Some(AgentToolCall::ExtractTable)
        ));
        assert!(matches!(
            parse_agent_instruction("截图"),
            Some(AgentToolCall::Screenshot)
        ));
        match parse_agent_instruction("点击 登录") {
            Some(AgentToolCall::Click { text, .. }) => {
                assert_eq!(text.as_deref(), Some("登录"))
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse_agent_instruction("填写 #name 张三") {
            Some(AgentToolCall::Fill { selector, value }) => {
                assert_eq!(selector, "#name");
                assert_eq!(value, "张三");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(parse_agent_instruction("帮我订机票").is_none());
        // Tool call wire format round-trips through the bridge.
        let cmd: BridgeCommand =
            serde_json::from_str(r#"{"type":"agent_tool","call":{"tool":"click","text":"登录"}}"#)
                .unwrap();
        assert!(matches!(cmd, BridgeCommand::AgentTool { .. }));
    }

    #[test]
    fn agent_tool_call_validation() {
        let ok = validate_agent_tool_call(&serde_json::json!({"tool":"extract_table"})).unwrap();
        assert!(matches!(ok, AgentToolCall::ExtractTable));
        assert!(!ok.is_write());
        let ok =
            validate_agent_tool_call(&serde_json::json!({"tool":"click","text":"登录"})).unwrap();
        assert!(ok.is_write());
        assert_eq!(ok.describe(), "点击「登录」");
        // Unknown tool / field / wrong type / missing required: reject.
        for bad in [
            serde_json::json!({"tool":"run_shell","cmd":"rm -rf /"}),
            serde_json::json!({"tool":"extract_text","url":"https://x"}),
            serde_json::json!({"tool":"click"}),
            serde_json::json!({"tool":"click","text":42}),
            serde_json::json!({"tool":"fill","selector":"#a"}),
            serde_json::json!({"tool":"fill","selector":"","value":"x"}),
            serde_json::json!({"tool":"save_to_bitable","title":"t","rows":[[1]]}),
            serde_json::json!("extract_table"),
            serde_json::json!({}),
        ] {
            assert!(
                validate_agent_tool_call(&bad).is_err(),
                "should reject {bad}"
            );
        }
        assert!(permission_granted(&["ai".into()], "ai.chat"));
    }

    #[test]
    fn bridge_command_wire_format() {
        let cmd: BridgeCommand =
            serde_json::from_str(r#"{"type":"navigate","input":"example.com"}"#).unwrap();
        assert!(matches!(cmd, BridgeCommand::Navigate { .. }));
    }
}
