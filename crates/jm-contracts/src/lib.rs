//! jm-contracts: protocol and shared types for jmspace.
//!
//! No business logic lives here. `jm-daemon`, `jm-shell` and
//! `jm-headless` all depend on this crate and never on each other,
//! so the daemon can be deployed standalone on a server and the
//! shell can connect to a local or remote daemon over HTTP/WS.

use serde::{Deserialize, Serialize};

/// Wire protocol version for bridge commands and the daemon API.
pub const PROTOCOL_VERSION: u32 = 1;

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
    /// e.g. ["data.kv", "data.collections", "files", "tasks", "ai"].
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
}

/// Canonical capability permission names. Legacy short names from
/// early manifests ("kv") normalize to the canonical form.
pub fn normalize_permission(p: &str) -> String {
    match p.trim() {
        "kv" => "data.kv".to_string(),
        "collections" => "data.collections".to_string(),
        other => other.to_string(),
    }
}

/// Does a manifest permission set grant `required` (canonical name)?
pub fn permission_granted(permissions: &[String], required: &str) -> bool {
    permissions
        .iter()
        .any(|p| normalize_permission(p) == required)
}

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
    /// Same-origin path the daemon serves the app from.
    pub entry_url: String,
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
    Navigate { input: String },
    Back,
    Forward,
    Reload,
    NewTab { url: Option<String> },
    CloseTab { id: u64 },
    ActivateTab { id: u64 },
    ToggleSidebar,
    OpenApp { app: String },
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
    fn bridge_command_wire_format() {
        let cmd: BridgeCommand =
            serde_json::from_str(r#"{"type":"navigate","input":"example.com"}"#).unwrap();
        assert!(matches!(cmd, BridgeCommand::Navigate { .. }));
    }
}
