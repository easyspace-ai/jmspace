//! base-shell: pure-Rust host + CEF browser views.
//!
//! Architecture (S0+S1):
//! - One CEF Views window. Top: chrome BrowserView (tab bar + address bar,
//!   `base://shell`). Middle: content Panel holding one BrowserView per tab
//!   (only the active tab is visible). Right: optional Agent sidebar
//!   BrowserView (`base://sidebar`).
//! - Shell UI pages are served by a custom `base://` scheme handler from
//!   HTML embedded in the binary (source in `ui/`).
//! - JS -> Rust bridge: base:// pages send JSON commands via
//!   `console.log("__BASE_CMD__" + JSON.stringify(cmd))`, received in the
//!   DisplayHandler. Commands are only accepted from `base://` sources,
//!   never from web pages. (CEF MessageRouter process messages were not
//!   delivered to the client in this Alloy BrowserView setup during the
//!   S0 spike, so the console channel is the transport for now; the JSON
//!   command protocol above it is unchanged.)
//! - Rust -> JS: state snapshots pushed via
//!   `window.__baseShellOnState(<json>)` into the chrome view.
//!   This command/state protocol is the seam later reused by the daemon
//!   and the Agent sidebar (see README).

use cef::*;
use std::sync::{Arc, Mutex, OnceLock};

mod agent;
mod browsing;
mod daemon;
mod downloads;
#[cfg(target_os = "macos")]
mod mac;

pub const CHROME_HEIGHT: i32 = 88;
pub const SIDEBAR_WIDTH: i32 = 340;
pub const LAUNCHER_URL: &str = "base://launcher";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Chrome,
    Sidebar,
    Tab(u64),
}

pub struct Tab {
    pub id: u64,
    pub view: BrowserView,
    pub title: String,
    pub url: String,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

pub struct Shell {
    pub tabs: Vec<Tab>,
    pub active_id: Option<u64>,
    pub next_tab_id: u64,
    pub chrome_view: Option<BrowserView>,
    pub sidebar_view: Option<BrowserView>,
    pub content_panel: Option<Panel>,
    pub window: Option<Window>,
    pub sidebar_visible: bool,
    pub chrome_rows: u32,
    pub find_open: bool,
    pub find_text: String,
    pub browser_count: usize,
    pub closing: bool,
}

impl Shell {
    fn new() -> Self {
        Self {
            tabs: Vec::new(),
            active_id: None,
            next_tab_id: 1,
            chrome_view: None,
            sidebar_view: None,
            content_panel: None,
            window: None,
            sidebar_visible: false,
            chrome_rows: 0,
            find_open: false,
            find_text: String::new(),
            browser_count: 0,
            closing: false,
        }
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.tabs.iter().find(|t| Some(t.id) == self.active_id)
    }
}

pub fn shell() -> &'static Mutex<Shell> {
    static SHELL: OnceLock<Mutex<Shell>> = OnceLock::new();
    SHELL.get_or_init(|| Mutex::new(Shell::new()))
}

fn lock() -> std::sync::MutexGuard<'static, Shell> {
    shell().lock().expect("shell mutex poisoned")
}

/// Resolve address-bar input to a URL: explicit schemes pass through,
/// domain-like input gets https://, everything else becomes a search.
pub fn resolve_input(input: &str) -> String {
    let input = input.trim();
    if input.is_empty() {
        return LAUNCHER_URL.to_string();
    }
    if input.contains("://") || input.starts_with("about:") || input.starts_with("base:") {
        return input.to_string();
    }
    let looks_like_domain = !input.contains(char::is_whitespace)
        && (input.contains('.') || input.starts_with("localhost"));
    if looks_like_domain {
        format!("https://{input}")
    } else {
        let q = urlencoding(input);
        format!("https://www.bing.com/search?q={q}")
    }
}

fn urlencoding(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn make_browser_view(role: Role, url: &str) -> Option<BrowserView> {
    let mut client = ShellClient::new(role);
    let mut delegate = ShellBrowserViewDelegate::new(role);
    let settings = BrowserSettings::default();
    let url = CefString::from(url);
    browser_view_create(
        Some(&mut client),
        Some(&url),
        Some(&settings),
        None,
        None,
        Some(&mut delegate),
    )
}

/// Create a tab. Must be called on the UI thread.
pub fn create_tab(url: &str, activate: bool) -> Option<u64> {
    let id = {
        let mut sh = lock();
        let id = sh.next_tab_id;
        sh.next_tab_id += 1;
        id
    };
    let view = make_browser_view(Role::Tab(id), url)?;
    // Never call CEF while holding the shell lock: CEF may synchronously
    // invoke handlers that need the lock (deadlock).
    let panel = lock().content_panel.clone();
    if let Some(panel) = panel {
        let mut v = View::from(&view);
        panel.add_child_view(Some(&mut v));
        v.set_visible(0);
    }
    let mut sh = lock();
    sh.tabs.push(Tab {
        id,
        view,
        title: String::new(),
        url: url.to_string(),
        loading: true,
        can_go_back: false,
        can_go_forward: false,
    });
    if activate || sh.active_id.is_none() {
        sh.active_id = Some(id);
    }
    drop(sh);
    refresh_visibility();
    push_state();
    Some(id)
}

pub fn activate_tab(id: u64) {
    {
        let mut sh = lock();
        if sh.tabs.iter().any(|t| t.id == id) {
            sh.active_id = Some(id);
        }
    }
    refresh_visibility();
    push_state();
    // Find bar follows the tab: re-run the search so the count
    // belongs to the newly active page.
    let (find_open, find_text) = {
        let sh = lock();
        (sh.find_open, sh.find_text.clone())
    };
    if find_open && !find_text.is_empty() {
        find_in_active(&find_text, true, false);
    }
}

pub fn close_tab(id: u64) {
    let (view, was_active, empty) = {
        let mut sh = lock();
        let Some(pos) = sh.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        let tab = sh.tabs.remove(pos);
        let was_active = sh.active_id == Some(id);
        if was_active {
            sh.active_id = sh
                .tabs
                .get(pos.min(sh.tabs.len().saturating_sub(1)))
                .map(|t| t.id);
        }
        let empty = sh.tabs.is_empty();
        (tab.view, was_active, empty)
    };
    let _ = was_active;
    let panel = lock().content_panel.clone();
    if let Some(panel) = panel {
        let mut v = View::from(&view);
        panel.remove_child_view(Some(&mut v));
    }
    if let Some(browser) = view.browser() {
        if let Some(host) = browser.host() {
            host.close_browser(1);
        }
    }
    if empty {
        // Keep the shell alive with a fresh launcher tab, like a browser
        // reopening its start page instead of quitting.
        create_tab(LAUNCHER_URL, true);
    } else {
        refresh_visibility();
        push_state();
    }
}

fn refresh_visibility() {
    let views: Vec<(BrowserView, bool)> = {
        let sh = lock();
        sh.tabs
            .iter()
            .map(|t| (t.view.clone(), Some(t.id) == sh.active_id))
            .collect()
    };
    for (view, visible) in views {
        View::from(&view).set_visible(visible as i32);
    }
    layout_views();
}

/// Trigger a Views relayout (box layouts in the window delegate do sizing).
pub fn layout_views() {
    let window = lock().window.clone();
    if let Some(window) = window {
        window.layout();
    }
}

pub fn navigate_active(input: &str) {
    let url = resolve_input(input);
    let browser = {
        let sh = lock();
        sh.active_tab().and_then(|t| t.view.browser())
    };
    if let Some(browser) = browser {
        if let Some(frame) = browser.main_frame() {
            frame.load_url(Some(&CefString::from(url.as_str())));
        }
    }
}

fn active_browser() -> Option<Browser> {
    lock().active_tab().and_then(|t| t.view.browser())
}

/// Snapshot of the active content tab for Agent tools.
pub(crate) fn active_tab_snapshot() -> Option<(u64, String, String, Browser)> {
    let sh = lock();
    let tab = sh.active_tab()?;
    let browser = tab.view.browser()?;
    Some((tab.id, tab.title.clone(), tab.url.clone(), browser))
}

pub(crate) fn sidebar_browser() -> Option<Browser> {
    lock().sidebar_view.clone().and_then(|v| v.browser())
}

/// Push active-tab context into the sidebar so its header follows
/// tab switches and navigation.
fn push_sidebar_state() {
    let (title, url) = {
        let sh = lock();
        match sh.active_tab() {
            Some(t) => (t.title.clone(), t.url.clone()),
            None => (String::new(), String::new()),
        }
    };
    let payload = serde_json::json!({ "tab_title": title, "tab_url": url });
    if let Some(frame) = sidebar_browser().and_then(|b| b.main_frame()) {
        let script = format!("window.__baseAgentOnState && window.__baseAgentOnState({payload});");
        frame.execute_java_script(
            Some(&CefString::from(script.as_str())),
            Some(&CefString::from("base://sidebar")),
            0,
        );
    }
}

pub fn toggle_sidebar() {
    let visible = {
        let mut sh = lock();
        sh.sidebar_visible = !sh.sidebar_visible;
        sh.sidebar_visible
    };
    let sidebar = lock().sidebar_view.clone();
    if let Some(view) = sidebar {
        View::from(&view).set_visible(visible as i32);
    }
    layout_views();
    push_state();
}

/// Push a state snapshot into the chrome view.
pub fn push_state() {
    let (json, chrome) = {
        let sh = lock();
        let tabs: Vec<serde_json::Value> = sh
            .tabs
            .iter()
            .map(|t| {
                serde_json::json!({
                    "id": t.id,
                    "title": t.title,
                    "url": t.url,
                    "loading": t.loading,
                    "can_go_back": t.can_go_back,
                    "can_go_forward": t.can_go_forward,
                })
            })
            .collect();
        let active_url = sh.active_tab().map(|t| t.url.clone()).unwrap_or_default();
        let state = serde_json::json!({
            "tabs": tabs,
            "active_id": sh.active_id,
            "sidebar_visible": sh.sidebar_visible,
            "active_bookmarked": browsing::is_bookmarked(&active_url),
            "active_recordable": browsing::recordable(&active_url),
            "zoom_percent": browsing::zoom_percent(&active_url),
            "downloads_active": downloads::active_count(),
        });
        (state.to_string(), sh.chrome_view.clone())
    };
    if let Some(browser) = chrome.and_then(|v| v.browser()) {
        if let Some(frame) = browser.main_frame() {
            let script = format!("window.__baseShellOnState && window.__baseShellOnState({json});");
            frame.execute_java_script(
                Some(&CefString::from(script.as_str())),
                Some(&CefString::from("base://shell")),
                0,
            );
        }
    }
    push_sidebar_state();
}

/// Push daemon status + app registry into launcher tabs. The
/// registry is fetched from the daemon over HTTP (no CORS needed:
/// the shell, not the page, does the fetch).
pub fn push_launcher_state() {
    push_launcher_state_msg(None);
}

/// Same, with a one-shot result message for the launcher banner
/// (install/approve/uninstall outcomes).
pub fn push_launcher_state_msg(message: Option<String>) {
    let origin = daemon::origin();
    let apps = daemon::fetch_registry(&origin);
    let payload = serde_json::json!({
        "daemon": daemon::status(),
        "health": daemon::health_json(),
        "apps": apps,
        "message": message,
        "settings": daemon::settings_json(),
    });
    let script =
        format!("window.__baseLauncherOnState && window.__baseLauncherOnState({payload});");
    let browsers: Vec<Browser> = {
        let sh = lock();
        sh.tabs
            .iter()
            .filter(|t| t.url.starts_with("base://launcher"))
            .filter_map(|t| t.view.browser())
            .collect()
    };
    for browser in browsers {
        if let Some(frame) = browser.main_frame() {
            frame.execute_java_script(
                Some(&CefString::from(script.as_str())),
                Some(&CefString::from("base://launcher")),
                0,
            );
        }
    }
}

fn tabs_with_url(prefix: &str) -> Vec<Browser> {
    let sh = lock();
    sh.tabs
        .iter()
        .filter(|t| t.url.starts_with(prefix))
        .filter_map(|t| t.view.browser())
        .collect()
}

fn push_to_tabs(prefix: &str, script: &str) {
    for browser in tabs_with_url(prefix) {
        if let Some(frame) = browser.main_frame() {
            frame.execute_java_script(
                Some(&CefString::from(script)),
                Some(&CefString::from(prefix)),
                0,
            );
        }
    }
}

/// Push the settings snapshot into settings tabs: daemon status +
/// live health, version/dirs/AI config, app registry, and the
/// cross-project job list (fetched host-side with the master
/// token; the page never holds it).
pub fn push_settings_state(message: Option<String>) {
    if tabs_with_url("base://settings").is_empty() {
        return;
    }
    let origin = daemon::origin();
    let payload = serde_json::json!({
        "daemon": daemon::status(),
        "health": daemon::health_json(),
        "apps": daemon::fetch_registry(&origin),
        "jobs": daemon::master_get("/api/jobs")
            .and_then(|v| v.get("jobs").cloned())
            .unwrap_or_else(|| serde_json::json!([])),
        "mcp": daemon::master_get("/api/mcp/status"),
        "settings": daemon::settings_json(),
        "message": message,
    });
    let script =
        format!("window.__baseSettingsOnState && window.__baseSettingsOnState({payload});");
    push_to_tabs("base://settings", &script);
}

/// Push Playground context: installed apps (project choices), the
/// selected project and its approved permissions. Resolving the
/// capability token happens host-side; only permissions cross
/// into the page.
pub fn push_playground_state(project: &str, message: Option<String>) {
    if tabs_with_url("base://playground").is_empty() {
        return;
    }
    let origin = daemon::origin();
    let apps: Vec<serde_json::Value> = daemon::fetch_registry(&origin)
        .iter()
        .map(|a| {
            serde_json::json!({
                "id": a.id,
                "name": a.name,
                "icon": a.icon,
                "source": a.source,
                "approved_permissions": a.approved_permissions,
            })
        })
        .collect();
    let (permissions, is_app, error) = match daemon::playground_token(project, false) {
        Ok((_, perms, is_app)) => (perms, is_app, None),
        Err(e) => (
            Vec::new(),
            project != jm_contracts::PLAYGROUND_PROJECT,
            Some(e),
        ),
    };
    let payload = serde_json::json!({
        "daemon": daemon::status(),
        "apps": apps,
        "project": project,
        "permissions": permissions,
        "is_app": is_app,
        "error": error,
        "message": message,
    });
    let script =
        format!("window.__basePlaygroundOnState && window.__basePlaygroundOnState({payload});");
    push_to_tabs("base://playground", &script);
}

/// Push history snapshot into history tabs.
pub fn push_history_state(message: Option<String>) {
    if tabs_with_url("base://history").is_empty() {
        return;
    }
    let payload = serde_json::json!({
        "history": browsing::history(),
        "message": message,
    });
    let script = format!("window.__baseHistoryOnState && window.__baseHistoryOnState({payload});");
    push_to_tabs("base://history", &script);
}

/// Push bookmarks snapshot into bookmarks tabs.
pub fn push_bookmarks_state(message: Option<String>) {
    if tabs_with_url("base://bookmarks").is_empty() {
        return;
    }
    let payload = serde_json::json!({
        "bookmarks": browsing::bookmarks(),
        "message": message,
    });
    let script =
        format!("window.__baseBookmarksOnState && window.__baseBookmarksOnState({payload});");
    push_to_tabs("base://bookmarks", &script);
}

/// Push downloads snapshot into downloads tabs.
pub fn push_downloads_state(message: Option<String>) {
    if tabs_with_url("base://downloads").is_empty() {
        return;
    }
    let payload = serde_json::json!({
        "downloads": downloads::records(),
        "download_dir": downloads::download_dir().to_string_lossy(),
        "message": message,
    });
    let script =
        format!("window.__baseDownloadsOnState && window.__baseDownloadsOnState({payload});");
    push_to_tabs("base://downloads", &script);
}

/// Push store snapshot into store tabs: curated catalog merged
/// with installed state (fetched host-side, master token).
pub fn push_store_state(message: Option<String>) {
    if tabs_with_url("base://store").is_empty() {
        return;
    }
    let payload = serde_json::json!({
        "daemon": daemon::status(),
        "catalog": daemon::master_get("/api/store/catalog"),
        "message": message,
    });
    let script = format!("window.__baseStoreOnState && window.__baseStoreOnState({payload});");
    push_to_tabs("base://store", &script);
}

/// Push a find result (count + active ordinal) into the chrome
/// find bar.
fn push_find_result(count: i32, ordinal: i32) {
    let payload = serde_json::json!({ "count": count, "ordinal": ordinal });
    let chrome = lock().chrome_view.clone();
    if let Some(frame) = chrome
        .and_then(|v| v.browser())
        .and_then(|b| b.main_frame())
    {
        let script = format!("window.__baseShellOnFind && window.__baseShellOnFind({payload});");
        frame.execute_java_script(
            Some(&CefString::from(script.as_str())),
            Some(&CefString::from("base://shell")),
            0,
        );
    }
}

// ---------------------------------------------------------------------------
// Find in page + zoom
// ---------------------------------------------------------------------------

/// Chrome zoom steps (percent). CEF zoom level is logarithmic:
/// factor = 1.2^level, so level = ln(percent/100) / ln(1.2).
const ZOOM_STEPS: [u32; 17] = [
    25, 33, 50, 67, 75, 80, 90, 100, 110, 125, 150, 175, 200, 250, 300, 400, 500,
];

fn zoom_level_for_percent(percent: u32) -> f64 {
    (percent as f64 / 100.0).ln() / 1.2f64.ln()
}

fn next_zoom_percent(current: u32, action: &str) -> u32 {
    match action {
        "in" => ZOOM_STEPS
            .iter()
            .copied()
            .find(|&p| p > current)
            .unwrap_or(500),
        "out" => ZOOM_STEPS
            .iter()
            .rev()
            .copied()
            .find(|&p| p < current)
            .unwrap_or(25),
        _ => 100,
    }
}

fn apply_zoom(browser: &Browser, percent: u32) {
    if let Some(host) = browser.host() {
        host.set_zoom_level(zoom_level_for_percent(percent));
    }
}

fn zoom_active(action: &str) {
    let (url, browser) = {
        let sh = lock();
        match sh.active_tab() {
            Some(t) => (t.url.clone(), t.view.browser()),
            None => return,
        }
    };
    // Zoom applies to web pages and APP origins; shell pages
    // (base://) keep 100% so the UI never scales itself away.
    if browsing::host_of(&url).is_none() {
        return;
    }
    let percent = next_zoom_percent(browsing::zoom_percent(&url), action);
    browsing::set_zoom_percent(&url, percent);
    if let Some(browser) = browser {
        apply_zoom(&browser, percent);
    }
    push_state();
}

fn find_in_active(text: &str, forward: bool, find_next: bool) {
    {
        let mut sh = lock();
        sh.find_text = text.to_string();
    }
    let Some(browser) = active_browser() else {
        return;
    };
    let Some(host) = browser.host() else { return };
    if text.is_empty() {
        host.stop_finding(1);
        push_find_result(0, 0);
        return;
    }
    host.find(
        Some(&CefString::from(text)),
        forward as i32,
        0,
        find_next as i32,
    );
    if !find_next {
        // A new CEF search only counts/highlights matches
        // (ordinal stays 0); a follow-up find_next activates
        // the first match, like Chrome selecting it on typing.
        host.find(Some(&CefString::from(text)), forward as i32, 0, 1);
    }
}

fn stop_find() {
    if let Some(host) = active_browser().and_then(|b| b.host()) {
        host.stop_finding(1);
    }
}

fn set_find_open(open: bool) {
    let chrome = {
        let mut sh = lock();
        if sh.find_open == open {
            return;
        }
        sh.find_open = open;
        sh.chrome_view.clone()
    };
    if let Some(view) = chrome {
        View::from(&view).invalidate_layout();
    }
    layout_views();
}

/// Ctrl/Cmd+F: open the find bar in chrome and focus its input
/// (chrome then reports FindBar{open:true} for the height).
fn open_find_bar() {
    set_find_open(true);
    let chrome = lock().chrome_view.clone();
    if let Some(frame) = chrome
        .and_then(|v| v.browser())
        .and_then(|b| b.main_frame())
    {
        frame.execute_java_script(
            Some(&CefString::from(
                "window.__baseShellOpenFind && window.__baseShellOpenFind();",
            )),
            Some(&CefString::from("base://shell")),
            0,
        );
    }
}

/// Reply to a chrome Suggest command.
fn push_suggestions(query: &str) {
    let payload = serde_json::json!({
        "query": query,
        "items": browsing::suggest(query, 8),
    });
    let chrome = lock().chrome_view.clone();
    if let Some(frame) = chrome
        .and_then(|v| v.browser())
        .and_then(|b| b.main_frame())
    {
        let script =
            format!("window.__baseShellOnSuggest && window.__baseShellOnSuggest({payload});");
        frame.execute_java_script(
            Some(&CefString::from(script.as_str())),
            Some(&CefString::from("base://shell")),
            0,
        );
    }
}

fn set_chrome_expanded(expanded: bool, rows: u32) {
    let rows = if expanded { rows.clamp(1, 8) } else { 0 };
    let chrome = {
        let mut sh = lock();
        if sh.chrome_rows == rows {
            return;
        }
        sh.chrome_rows = rows;
        sh.chrome_view.clone()
    };
    // Preferred size changed; invalidate so the box layout
    // re-queries the delegate instead of keeping 88px.
    if let Some(view) = chrome {
        View::from(&view).invalidate_layout();
    }
    layout_views();
}

/// Bridge commands are defined in jm-contracts (shared protocol).
type Command = jm_contracts::BridgeCommand;

/// Where a bridge command came from. History/bookmark data is
/// only exposed to the chrome view and their own pages; other
/// base:// pages (and, already, web pages) cannot read it.
#[derive(Clone, Debug, PartialEq)]
enum CmdSource {
    Chrome,
    Sidebar,
    TabUrl(String),
    Internal,
}

fn authorize(cmd: &Command, source: &CmdSource) -> bool {
    use jm_contracts::BridgeCommand::*;
    match cmd {
        Suggest { .. } | ToggleBookmark | ChromeExpanded { .. } => {
            matches!(source, CmdSource::Chrome | CmdSource::Internal)
        }
        RefreshStore | StoreInstall { .. } => {
            matches!(source, CmdSource::TabUrl(u) if u.starts_with("base://store"))
        }
        RefreshHistory | DeleteHistory { .. } | ClearHistory => {
            matches!(source, CmdSource::TabUrl(u) if u.starts_with("base://history"))
        }
        RefreshBookmarks | AddBookmark { .. } | UpdateBookmark { .. } | DeleteBookmark { .. } => {
            matches!(source, CmdSource::TabUrl(u) if u.starts_with("base://bookmarks"))
        }
        FindInPage { .. } | StopFind | FindBar { .. } | Zoom { .. } => {
            matches!(source, CmdSource::Chrome | CmdSource::Internal)
        }
        RefreshDownloads
        | CancelDownload { .. }
        | OpenDownload { .. }
        | RevealDownload { .. }
        | DeleteDownload { .. }
        | ClearDownloads => {
            matches!(source, CmdSource::TabUrl(u) if u.starts_with("base://downloads"))
        }
        _ => true,
    }
}

wrap_task! {
    struct CommandTask {
        cmd: Arc<Mutex<Option<(Command, CmdSource)>>>,
    }

    impl Task {
        fn execute(&self) {
            if let Some((cmd, source)) = self.cmd.lock().expect("cmd mutex").take() {
                if authorize(&cmd, &source) {
                    handle_command(cmd);
                } else {
                    eprintln!("[bridge] command rejected for source {source:?}");
                }
            }
        }
    }
}

fn post_command(cmd: Command, source: CmdSource) {
    let mut task = CommandTask::new(Arc::new(Mutex::new(Some((cmd, source)))));
    post_task(ThreadId::UI, Some(&mut task));
}

fn handle_command(cmd: Command) {
    match cmd {
        Command::Ready => {
            push_state();
            push_launcher_state();
            push_settings_state(None);
            push_playground_state(jm_contracts::PLAYGROUND_PROJECT, None);
            push_history_state(None);
            push_bookmarks_state(None);
            push_downloads_state(None);
            push_store_state(None);
        }
        Command::Navigate { input } => navigate_active(&input),
        Command::Back => {
            if let Some(b) = active_browser() {
                b.go_back();
            }
        }
        Command::Forward => {
            if let Some(b) = active_browser() {
                b.go_forward();
            }
        }
        Command::Reload => {
            if let Some(b) = active_browser() {
                b.reload();
            }
        }
        Command::NewTab { url } => {
            create_tab(url.as_deref().unwrap_or(LAUNCHER_URL), true);
        }
        Command::CloseTab { id } => close_tab(id),
        Command::ActivateTab { id } => activate_tab(id),
        Command::ToggleSidebar => toggle_sidebar(),
        Command::AgentTool { call } => agent::run(call),
        Command::AgentInstruction { text } => agent::run_instruction(&text),
        Command::AgentPlanRun { steps, resume_from } => agent::run_plan(steps, resume_from),
        Command::AgentCreateApp {
            prompt,
            revise_app_id,
        } => agent::create_app(&prompt, revise_app_id),
        Command::AgentInstallDraft { draft_id } => agent::install_draft(&draft_id),
        Command::AgentDiscardDraft { draft_id } => agent::discard_draft(&draft_id),
        Command::AgentRollbackApp { app_id } => agent::rollback_app(&app_id),
        Command::OpenApp { app } => {
            // Hosted apps are served by jm-daemon from their own
            // origin (<app>.localhost:<port>); the registry entry
            // carries that URL. Unbuilt apps get the placeholder.
            let origin = daemon::origin();
            let info = daemon::fetch_registry(&origin)
                .into_iter()
                .find(|a| a.id == app);
            match info {
                Some(info) if info.built && info.entry_url.starts_with("http") => {
                    navigate_active(&info.entry_url)
                }
                Some(info) if info.built => navigate_active(&daemon::app_url(&app)),
                _ => navigate_active(&format!("base://app/{app}")),
            }
        }
        Command::InstallApp { path } => {
            app_admin_action(
                "/api/apps/import".to_string(),
                serde_json::json!({ "path": path }),
                "已导入，请在启动器确认权限后启用。".to_string(),
            );
        }
        Command::ApproveApp { app } => {
            app_admin_action(
                format!("/api/apps/{app}/approve"),
                serde_json::json!({}),
                "权限已批准，APP 可正常使用。".to_string(),
            );
        }
        Command::SaveAiConfig {
            base_url,
            model,
            api_key,
        } => {
            app_admin_action(
                "/api/ai/config".to_string(),
                serde_json::json!({
                    "base_url": base_url,
                    "model": model,
                    "api_key": api_key,
                }),
                "AI 模型配置已保存，立即生效。".to_string(),
            );
        }
        Command::TestAiConfig => test_ai_config(),
        Command::RefreshSettings => push_settings_state(None),
        Command::SetMcpEnabled { enabled } => {
            app_admin_action(
                "/api/mcp/config".to_string(),
                serde_json::json!({ "enabled": enabled }),
                if enabled {
                    "MCP 已开启：外部 AI 可连接，写操作仍需在此批准。".to_string()
                } else {
                    "MCP 已关闭：外部 AI 的工具调用将被拒绝。".to_string()
                },
            );
        }
        Command::McpPendingDecision { id, approve } => {
            app_admin_action(
                format!(
                    "/api/mcp/pending/{id}/{}",
                    if approve { "approve" } else { "reject" }
                ),
                serde_json::json!({}),
                if approve {
                    "已批准并生效。".to_string()
                } else {
                    "已拒绝，未生效。".to_string()
                },
            );
        }
        Command::PlaygroundSelect { project } => {
            // Token resolution does HTTP; keep it off the UI thread.
            std::thread::spawn(move || {
                let mut task = PlaygroundStateTask::new(Arc::new(Mutex::new(Some(project))));
                post_task(ThreadId::UI, Some(&mut task));
            });
        }
        Command::PlaygroundRequest {
            id,
            project,
            method,
            path,
            body,
            user_session,
        } => playground_request(id, project, method, path, body, user_session),
        Command::PlaygroundSubscribe {
            id,
            project,
            collections,
            user_session,
        } => playground_subscribe(id, project, collections, user_session),
        Command::PlaygroundUnsubscribe { id } => playground_unsubscribe(id),
        Command::Suggest { query } => push_suggestions(&query),
        Command::ChromeExpanded { expanded, rows } => set_chrome_expanded(expanded, rows),
        Command::ToggleBookmark => {
            let (url, title) = {
                let sh = lock();
                match sh.active_tab() {
                    Some(t) => (t.url.clone(), t.title.clone()),
                    None => (String::new(), String::new()),
                }
            };
            browsing::toggle_bookmark(&url, &title);
            push_state();
            push_bookmarks_state(None);
        }
        Command::RefreshStore => push_store_state(None),
        Command::StoreInstall {
            kind,
            id,
            url,
            repo,
        } => {
            app_admin_action(
                "/api/store/install".to_string(),
                serde_json::json!({
                    "kind": kind, "id": id, "url": url, "repo": repo,
                }),
                "已安装，请批准权限后启用（商店页或启动器）。".to_string(),
            );
        }
        Command::RefreshHistory => push_history_state(None),
        Command::DeleteHistory { url } => {
            browsing::delete_history(&url);
            push_history_state(Some("已删除该条历史记录。".to_string()));
        }
        Command::ClearHistory => {
            browsing::clear_history();
            push_history_state(Some("浏览历史已清空。书签不受影响。".to_string()));
        }
        Command::RefreshBookmarks => push_bookmarks_state(None),
        Command::AddBookmark { url, title, folder } => {
            let msg = match browsing::add_bookmark(&url, &title, &folder) {
                Ok(()) => "书签已添加。".to_string(),
                Err(e) => format!("添加失败：{e}"),
            };
            push_bookmarks_state(Some(msg));
            push_state();
        }
        Command::UpdateBookmark {
            id,
            title,
            url,
            folder,
        } => {
            let msg = match browsing::update_bookmark(&id, &title, &url, &folder) {
                Ok(()) => "书签已更新。".to_string(),
                Err(e) => format!("更新失败：{e}"),
            };
            push_bookmarks_state(Some(msg));
            push_state();
        }
        Command::DeleteBookmark { id } => {
            browsing::delete_bookmark(&id);
            push_bookmarks_state(Some("书签已删除。".to_string()));
            push_state();
        }
        Command::FindInPage {
            text,
            forward,
            find_next,
        } => find_in_active(&text, forward, find_next),
        Command::StopFind => stop_find(),
        Command::FindBar { open } => set_find_open(open),
        Command::Zoom { action } => zoom_active(&action),
        Command::RefreshDownloads => push_downloads_state(None),
        Command::CancelDownload { id } => {
            let msg = if downloads::cancel(id) {
                "正在取消下载…".to_string()
            } else {
                "该下载已不在进行中。".to_string()
            };
            push_downloads_state(Some(msg));
        }
        Command::OpenDownload { id } => {
            let msg = match downloads::record_path(id) {
                Some(path) => match downloads::open_path(&path) {
                    Ok(()) => "已用默认应用打开。".to_string(),
                    Err(e) => e,
                },
                None => "下载记录不存在。".to_string(),
            };
            push_downloads_state(Some(msg));
        }
        Command::RevealDownload { id } => {
            let msg = match downloads::record_path(id) {
                Some(path) => match downloads::reveal_path(&path) {
                    Ok(()) => "已在文件管理器中显示。".to_string(),
                    Err(e) => e,
                },
                None => "下载记录不存在。".to_string(),
            };
            push_downloads_state(Some(msg));
        }
        Command::DeleteDownload { id } => {
            downloads::delete_record(id);
            push_downloads_state(Some("记录已删除，文件仍在下载目录。".to_string()));
        }
        Command::ClearDownloads => {
            downloads::clear_finished();
            push_downloads_state(Some(
                "已清除完成/失败的下载记录，文件不受影响。".to_string(),
            ));
        }
        Command::UninstallApp { app, delete_data } => {
            app_admin_action(
                format!("/api/apps/{app}/uninstall"),
                serde_json::json!({ "delete_data": delete_data }),
                if delete_data {
                    "已卸载，数据已删除。".to_string()
                } else {
                    "已卸载，数据已保留（重装后仍在，需重新批准权限）。".to_string()
                },
            );
        }
    }
}

wrap_task! {
    struct LauncherMsgTask {
        message: Arc<Mutex<Option<String>>>,
    }

    impl Task {
        fn execute(&self) {
            let message = self.message.lock().expect("launcher msg").take();
            push_launcher_state_msg(message.clone());
            // Settings shows the same apps/AI state; keep it fresh
            // after install/approve/uninstall/save-config actions.
            push_settings_state(message.clone());
            push_store_state(message);
        }
    }
}

/// Run a master-token app-admin call off the UI thread, then
/// refresh the launcher with the outcome.
fn app_admin_action(path: String, body: serde_json::Value, ok_message: String) {
    std::thread::spawn(move || {
        let message = match daemon::master_post(&path, &body, 60) {
            Ok(v) => {
                // Import returns the AppInfo; name it in the banner.
                // MCP decisions return a result sentence; show it.
                if let Some(result) = v.get("result").and_then(|n| n.as_str()) {
                    result.to_string()
                } else {
                    match v.get("name").and_then(|n| n.as_str()) {
                        Some(name) => format!("「{name}」{ok_message}"),
                        None => ok_message,
                    }
                }
            }
            Err(e) => format!("操作失败：{e}"),
        };
        let mut task = LauncherMsgTask::new(Arc::new(Mutex::new(Some(message))));
        post_task(ThreadId::UI, Some(&mut task));
    });
}

wrap_task! {
    struct PlaygroundStateTask {
        project: Arc<Mutex<Option<String>>>,
    }

    impl Task {
        fn execute(&self) {
            if let Some(project) = self.project.lock().expect("playground project").take() {
                push_playground_state(&project, None);
            }
        }
    }
}

wrap_task! {
    struct ScriptTask {
        prefix: Arc<Mutex<Option<String>>>,
        script: Arc<Mutex<Option<String>>>,
    }

    impl Task {
        fn execute(&self) {
            let prefix = self.prefix.lock().expect("script prefix").take();
            let script = self.script.lock().expect("script body").take();
            if let (Some(prefix), Some(script)) = (prefix, script) {
                push_to_tabs(&prefix, &script);
            }
        }
    }
}

fn post_script(prefix: &str, script: String) {
    let mut task = ScriptTask::new(
        Arc::new(Mutex::new(Some(prefix.to_string()))),
        Arc::new(Mutex::new(Some(script))),
    );
    post_task(ThreadId::UI, Some(&mut task));
}

/// Settings "测试连接": one minimal chat through the gateway,
/// host-side with the master token. Result (model reply excerpt
/// or the daemon's explicit error) goes back into settings tabs.
fn test_ai_config() {
    std::thread::spawn(move || {
        let payload = match daemon::master_post(
            "/api/ai/chat",
            &serde_json::json!({
                "messages": [{ "role": "user", "content": "ping" }],
                "max_tokens": 16,
            }),
            70,
        ) {
            Ok(v) => {
                let model = v.get("model").and_then(|m| m.as_str()).unwrap_or("");
                let content = v.get("content").and_then(|c| c.as_str()).unwrap_or("");
                let excerpt: String = content.chars().take(80).collect();
                serde_json::json!({
                    "ok": true,
                    "message": format!("连接成功：模型 {model} 已回复「{excerpt}」"),
                })
            }
            Err(e) => serde_json::json!({
                "ok": false,
                "message": format!("连接失败：{e}"),
            }),
        };
        post_script(
            "base://settings",
            format!("window.__baseSettingsOnAiTest && window.__baseSettingsOnAiTest({payload});"),
        );
    });
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0] as u32,
            *chunk.get(1).unwrap_or(&0) as u32,
            *chunk.get(2).unwrap_or(&0) as u32,
        ];
        let n = (b[0] << 16) | (b[1] << 8) | b[2];
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Validate a Playground proxy path: only the selected project's
/// data/function routes, the AI gateway, and /health. This is
/// what keeps editor code inside its chosen project even though
/// the host performs the call.
fn playground_path_allowed(project: &str, path: &str) -> bool {
    if path.contains("..") || path.contains("token=") || path.contains('\\') {
        return false;
    }
    let clean = path.split('?').next().unwrap_or(path);
    clean == "/health"
        || clean.starts_with("/api/ai/")
        || clean.starts_with(&format!("/api/projects/{project}/"))
}

/// Proxy one Playground API call with the project's capability
/// token (host-held). Binary bodies (file downloads) cross back
/// base64-encoded; JSON/text bodies as plain text.
fn playground_request(
    id: u64,
    project: String,
    method: String,
    path: String,
    body: Option<serde_json::Value>,
    user_session: Option<String>,
) {
    std::thread::spawn(move || {
        let reply = |status: u16, content_type: &str, body: Vec<u8>| {
            let (text, b64) = match String::from_utf8(body.clone()) {
                Ok(t) => (Some(t), None),
                Err(_) => (None, Some(base64_encode(&body))),
            };
            let payload = serde_json::json!({
                "id": id,
                "status": status,
                "content_type": content_type,
                "body": text,
                "body_base64": b64,
            });
            post_script(
                "base://playground",
                format!(
                    "window.__basePlaygroundOnResponse && window.__basePlaygroundOnResponse({payload});"
                ),
            );
        };
        let fail = |status: u16, message: &str| {
            reply(
                status,
                "application/json",
                serde_json::json!({ "error": message })
                    .to_string()
                    .into_bytes(),
            );
        };
        if !matches!(method.as_str(), "GET" | "POST" | "PUT" | "DELETE") {
            fail(400, "Playground 只支持 GET/POST/PUT/DELETE");
            return;
        }
        if !jm_contracts::valid_project_id(&project) || !playground_path_allowed(&project, &path) {
            fail(
                403,
                "Playground 只能访问当前所选 project 的 API（/api/projects/<project>/…、/api/ai/…、/health）",
            );
            return;
        }
        let body_text = body.as_ref().map(|b| b.to_string()).unwrap_or_default();
        let timeout = if path.starts_with("/api/ai/chat") {
            70
        } else if path.ends_with("/run") {
            35
        } else {
            15
        };
        // One retry with a fresh token on 401 (approval change
        // rotates app tokens; the cache may be stale).
        for attempt in 0..2 {
            let (token, _, _) = match daemon::playground_token(&project, attempt > 0) {
                Ok(t) => t,
                Err(e) => {
                    fail(502, &e);
                    return;
                }
            };
            match daemon::http_request_full(
                &method,
                &daemon::origin(),
                &path,
                &token,
                &body_text,
                timeout,
                user_session.as_deref(),
            ) {
                Some((401, _, _)) if attempt == 0 => continue,
                Some((status, content_type, resp_body)) => {
                    reply(status, &content_type, resp_body);
                    return;
                }
                None => {
                    fail(502, "daemon 无响应（未运行或超时）");
                    return;
                }
            }
        }
    });
}

/// Live Playground realtime subscriptions: id -> stop flag.
fn playground_subs()
-> &'static Mutex<std::collections::HashMap<u64, Arc<std::sync::atomic::AtomicBool>>> {
    static SUBS: OnceLock<
        Mutex<std::collections::HashMap<u64, Arc<std::sync::atomic::AtomicBool>>>,
    > = OnceLock::new();
    SUBS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn playground_unsubscribe(id: u64) {
    if let Some(stop) = playground_subs()
        .lock()
        .expect("playground subs")
        .remove(&id)
    {
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Host-side SSE relay for Playground `base.realtime.subscribe`:
/// the capability token stays in this process; frames are pushed
/// to the page as JSON. Reconnects with Last-Event-ID replay
/// (daemon drops slow consumers; replay/resync covers the gap)
/// until the page unsubscribes. Auth failures surface as an
/// `error` frame and stop the loop.
fn playground_subscribe(
    id: u64,
    project: String,
    collections: Option<Vec<String>>,
    user_session: Option<String>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let stop = Arc::new(AtomicBool::new(false));
    playground_subs()
        .lock()
        .expect("playground subs")
        .insert(id, stop.clone());
    std::thread::spawn(move || {
        let push = |event: &str, data: serde_json::Value| {
            let payload = serde_json::json!({ "id": id, "event": event, "data": data });
            post_script(
                "base://playground",
                format!(
                    "window.__basePlaygroundOnEvent && window.__basePlaygroundOnEvent({payload});"
                ),
            );
        };
        if !jm_contracts::valid_project_id(&project) {
            push(
                "error",
                serde_json::json!({ "error": "invalid project id" }),
            );
            playground_unsubscribe(id);
            return;
        }
        let mut path = format!("/api/projects/{project}/realtime");
        if let Some(cols) = &collections {
            let cols: Vec<&str> = cols
                .iter()
                .map(|c| c.trim())
                .filter(|c| jm_contracts::valid_project_id(c))
                .collect();
            if !cols.is_empty() {
                path = format!("{path}?collections={}", cols.join(","));
            }
        }
        let mut last_id: Option<u64> = None;
        let mut backoff_ms = 500u64;
        while !stop.load(Ordering::Relaxed) {
            let (token, _, _) = match daemon::playground_token(&project, false) {
                Ok(t) => t,
                Err(e) => {
                    push("error", serde_json::json!({ "error": e }));
                    break;
                }
            };
            let mut on_frame = |event: &str, data: &str| {
                let parsed: serde_json::Value =
                    serde_json::from_str(data).unwrap_or(serde_json::Value::Null);
                push(event, parsed);
            };
            match daemon::stream_sse(
                &daemon::origin(),
                &path,
                &token,
                user_session.as_deref(),
                last_id,
                &stop,
                &mut on_frame,
            ) {
                Ok(seen) => {
                    last_id = seen.or(last_id);
                    backoff_ms = 500;
                }
                Err(e) => {
                    if e.contains("HTTP 401") || e.contains("HTTP 403") {
                        // Token may have rotated (approval change):
                        // refresh once, then give up loudly.
                        if daemon::playground_token(&project, true).is_err() {
                            push("error", serde_json::json!({ "error": e }));
                            break;
                        }
                        if backoff_ms > 500 {
                            push("error", serde_json::json!({ "error": e }));
                            break;
                        }
                    }
                }
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
            backoff_ms = (backoff_ms * 2).min(10_000);
        }
        playground_subs()
            .lock()
            .expect("playground subs")
            .remove(&id);
    });
}

// ---------------------------------------------------------------------------
// CEF client + handlers (one client instance per browser view, tagged by role)
// ---------------------------------------------------------------------------

wrap_client! {
    pub struct ShellClient {
        role: Role,
    }

    impl Client {
        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(ShellDisplayHandler::new(self.role))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(ShellLifeSpanHandler::new(self.role))
        }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(ShellLoadHandler::new(self.role))
        }
        fn request_handler(&self) -> Option<RequestHandler> {
            Some(ShellRequestHandler::new(self.role))
        }
        fn keyboard_handler(&self) -> Option<KeyboardHandler> {
            Some(ShellKeyboardHandler::new(self.role))
        }
        fn download_handler(&self) -> Option<DownloadHandler> {
            Some(ShellDownloadHandler::new(self.role))
        }
        fn find_handler(&self) -> Option<FindHandler> {
            Some(ShellFindHandler::new(self.role))
        }
    }
}

wrap_download_handler! {
    struct ShellDownloadHandler {
        role: Role,
    }

    impl DownloadHandler {
        fn can_download(
            &self,
            _browser: Option<&mut Browser>,
            _url: Option<&CefString>,
            _request_method: Option<&CefString>,
        ) -> i32 {
            // Only content tabs download; chrome/sidebar never do.
            matches!(self.role, Role::Tab(_)) as i32
        }

        fn on_before_download(
            &self,
            _browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            suggested_name: Option<&CefString>,
            callback: Option<&mut BeforeDownloadCallback>,
        ) -> i32 {
            let (Some(item), Some(callback)) = (download_item, callback) else {
                return 0;
            };
            let name = suggested_name
                .map(|n| n.to_string())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| CefString::from(&item.suggested_file_name()).to_string());
            let url = CefString::from(&item.url()).to_string();
            let (_id, path) = downloads::begin(item.id(), &name, &url);
            // No save dialog: straight into the download dir,
            // progress tracked on the downloads page + badge.
            callback.cont(Some(&CefString::from(path.to_string_lossy().as_ref())), 0);
            push_downloads_state(None);
            push_state();
            1
        }

        fn on_download_updated(
            &self,
            _browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            callback: Option<&mut DownloadItemCallback>,
        ) {
            let Some(item) = download_item else { return };
            let full_path = CefString::from(&item.full_path()).to_string();
            let refresh = downloads::update(
                item.id(),
                callback.cloned(),
                item.total_bytes(),
                item.received_bytes(),
                item.percent_complete(),
                item.current_speed(),
                item.is_complete() != 0,
                item.is_canceled() != 0,
                item.is_interrupted() != 0,
                &full_path,
            );
            if refresh {
                push_downloads_state(None);
                push_state();
            }
        }
    }
}

wrap_find_handler! {
    struct ShellFindHandler {
        role: Role,
    }

    impl FindHandler {
        fn on_find_result(
            &self,
            _browser: Option<&mut Browser>,
            _identifier: i32,
            count: i32,
            _selection_rect: Option<&Rect>,
            active_match_ordinal: i32,
            _final_update: i32,
        ) {
            // Only the active tab's results drive the find bar.
            if let Role::Tab(id) = self.role {
                if lock().active_id == Some(id) {
                    push_find_result(count, active_match_ordinal);
                }
            }
        }
    }
}

wrap_display_handler! {
    struct ShellDisplayHandler {
        role: Role,
    }

    impl DisplayHandler {
        fn on_title_change(&self, _browser: Option<&mut Browser>, title: Option<&CefString>) {
            if let Role::Tab(id) = self.role {
                let title = title.map(|t| t.to_string()).unwrap_or_default();
                let url = {
                    let mut sh = lock();
                    match sh.tabs.iter_mut().find(|t| t.id == id) {
                        Some(tab) => {
                            tab.title = title.clone();
                            tab.url.clone()
                        }
                        None => String::new(),
                    }
                };
                if !url.starts_with(&daemon::origin()) {
                    browsing::update_title(&url, &title);
                }
                push_state();
            }
        }

        fn on_address_change(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            url: Option<&CefString>,
        ) {
            if let Role::Tab(id) = self.role {
                if frame.map(|f| f.is_main()).unwrap_or(0) == 0 {
                    return;
                }
                let url = url.map(|u| u.to_string()).unwrap_or_default();
                let (prev, title) = {
                    let mut sh = lock();
                    match sh.tabs.iter_mut().find(|t| t.id == id) {
                        Some(tab) => {
                            let prev = std::mem::replace(&mut tab.url, url.clone());
                            (prev, tab.title.clone())
                        }
                        None => (String::new(), String::new()),
                    }
                };
                // Record web visits only (not shell pages, APP
                // origins, or the daemon console). Same-URL
                // address events (reload/hash) don't recount.
                if url != prev && !url.starts_with(&daemon::origin()) {
                    browsing::record_visit(&url, &title);
                }
                // Per-site zoom memory: re-apply on navigation
                // (Chromium also remembers per host, but the
                // shell store is the source of truth shown in
                // the toolbar and survives profile resets).
                if browsing::host_of(&url).is_some() {
                    if let Some(browser) = browser {
                        apply_zoom(browser, browsing::zoom_percent(&url));
                    }
                }
                push_state();
            }
        }

        fn on_console_message(
            &self,
            _browser: Option<&mut Browser>,
            _level: LogSeverity,
            message: Option<&CefString>,
            source: Option<&CefString>,
            _line: i32,
        ) -> i32 {
            // Bridge transport: base:// pages send commands as
            // console.log("__BASE_CMD__" + JSON). Only base:// sources are
            // honored; web pages cannot drive the shell.
            let source = source.map(|s| s.to_string()).unwrap_or_default();
            // Authorize by view role (chrome/sidebar are always ours) or by
            // the tab's current URL being a base:// page (launcher/apps).
            // `source` alone is unreliable: it is empty for some callers.
            let allowed = source.starts_with("base://")
                || match self.role {
                    Role::Chrome | Role::Sidebar => true,
                    Role::Tab(id) => lock()
                        .tabs
                        .iter()
                        .find(|t| t.id == id)
                        .map(|t| t.url.starts_with("base://"))
                        .unwrap_or(false),
                };
            if !allowed {
                return 0;
            }
            let message = message.map(|m| m.to_string()).unwrap_or_default();
            let Some(json) = message.strip_prefix("__BASE_CMD__") else {
                return 0;
            };
            match serde_json::from_str::<Command>(json) {
                // Defer: creating/closing BrowserViews inside a CEF callback
                // re-enters CEF and can deadlock; run on the UI thread queue.
                Ok(cmd) => {
                    let source = match self.role {
                        Role::Chrome => CmdSource::Chrome,
                        Role::Sidebar => CmdSource::Sidebar,
                        Role::Tab(id) => CmdSource::TabUrl(
                            lock()
                                .tabs
                                .iter()
                                .find(|t| t.id == id)
                                .map(|t| t.url.clone())
                                .unwrap_or_default(),
                        ),
                    };
                    post_command(cmd, source);
                }
                Err(e) => eprintln!("[bridge] bad command {json}: {e}"),
            }
            1
        }
    }
}

wrap_load_handler! {
    struct ShellLoadHandler {
        role: Role,
    }

    impl LoadHandler {
        fn on_loading_state_change(
            &self,
            _browser: Option<&mut Browser>,
            is_loading: i32,
            can_go_back: i32,
            can_go_forward: i32,
        ) {
            if let Role::Tab(id) = self.role {
                {
                    let mut sh = lock();
                    if let Some(tab) = sh.tabs.iter_mut().find(|t| t.id == id) {
                        tab.loading = is_loading != 0;
                        tab.can_go_back = can_go_back != 0;
                        tab.can_go_forward = can_go_forward != 0;
                    }
                }
                push_state();
            }
        }
    }
}

wrap_life_span_handler! {
    struct ShellLifeSpanHandler {
        role: Role,
    }

    impl LifeSpanHandler {
        fn on_after_created(&self, _browser: Option<&mut Browser>) {
            lock().browser_count += 1;
        }

        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: i32,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            _target_disposition: WindowOpenDisposition,
            _user_gesture: i32,
            _popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut i32>,
        ) -> i32 {
            // Popups become new tabs in the shell instead of OS windows.
            let url = target_url
                .map(|u| u.to_string())
                .filter(|u| !u.is_empty())
                .unwrap_or_else(|| LAUNCHER_URL.to_string());
            post_command(Command::NewTab { url: Some(url) }, CmdSource::Internal);
            1
        }

        fn do_close(&self, _browser: Option<&mut Browser>) -> i32 {
            0
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            let mut sh = lock();
            sh.browser_count = sh.browser_count.saturating_sub(1);
            if sh.browser_count == 0 {
                drop(sh);
                quit_message_loop();
            }
        }
    }
}

wrap_request_handler! {
    struct ShellRequestHandler {
        role: Role,
    }

    impl RequestHandler {
        fn on_before_browse(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            _user_gesture: i32,
            _is_redirect: i32,
        ) -> i32 {
            0
        }

        fn on_render_process_terminated(
            &self,
            _browser: Option<&mut Browser>,
            _status: TerminationStatus,
            _error_code: i32,
            _error_string: Option<&CefString>,
        ) {
        }
    }
}

/// Editing command dispatched by the host for Cmd/Ctrl edit keys.
enum EditCommand {
    Copy,
    Cut,
    Paste,
    PasteMatchStyle,
    SelectAll,
    Undo,
    Redo,
}

/// CEF's `os_event` argument type differs per platform.
#[cfg(target_os = "macos")]
type OsEventArg<'a> = *mut u8;
#[cfg(target_os = "windows")]
type OsEventArg<'a> = Option<&'a mut sys::MSG>;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
type OsEventArg<'a> = Option<&'a mut sys::XEvent>;

wrap_keyboard_handler! {
    struct ShellKeyboardHandler {
        role: Role,
    }

    impl KeyboardHandler {
        fn on_pre_key_event(
            &self,
            browser: Option<&mut Browser>,
            event: Option<&KeyEvent>,
            _os_event: OsEventArg<'_>,
            _is_keyboard_shortcut: Option<&mut i32>,
        ) -> i32 {
            let Some(event) = event else { return 0 };
            // RAWKEYDOWN = 0 in cef_key_event_type_t.
            if sys::cef_key_event_type_t::from(event.type_) != sys::cef_key_event_type_t::KEYEVENT_RAWKEYDOWN {
                return 0;
            }
            // Esc closes the find bar (only while it is open, so
            // pages keep their own Esc handling otherwise).
            if event.windows_key_code == 27 && lock().find_open {
                post_command(Command::FindBar { open: false }, CmdSource::Internal);
                post_command(Command::StopFind, CmdSource::Internal);
                let chrome = lock().chrome_view.clone();
                if let Some(frame) =
                    chrome.and_then(|v| v.browser()).and_then(|b| b.main_frame())
                {
                    frame.execute_java_script(
                        Some(&CefString::from(
                            "window.__baseShellCloseFind && window.__baseShellCloseFind();",
                        )),
                        Some(&CefString::from("base://shell")),
                        0,
                    );
                }
                return 1;
            }
            let mods = event.modifiers;
            let accel = mods & (sys::cef_event_flags_t::EVENTFLAG_CONTROL_DOWN.0 as u32) != 0
                || mods & (sys::cef_event_flags_t::EVENTFLAG_COMMAND_DOWN.0 as u32) != 0;
            if !accel {
                return 0;
            }
            // Edit commands: Cmd/Ctrl+C/X/V/A/Z/Y must work in every
            // view (address bar, APP pages, sidebar, Playground).
            // Alloy has no native Edit menu to dispatch these: on
            // macOS the menu key equivalents never fire (the bundle
            // ships no MainMenu.nib) and Ctrl is not an editing
            // modifier in Blink's Mac key bindings, so both Cmd and
            // Ctrl were dead there. The host therefore maps both
            // modifiers to the focused frame's edit commands on all
            // platforms and swallows the key, so the renderer does
            // not also apply its own (Linux/Windows) handling and
            // paste twice. Alt combos are left to the page.
            let alt = mods & (sys::cef_event_flags_t::EVENTFLAG_ALT_DOWN.0 as u32) != 0;
            if !alt {
                let shift =
                    mods & (sys::cef_event_flags_t::EVENTFLAG_SHIFT_DOWN.0 as u32) != 0;
                let edit = match (event.windows_key_code, shift) {
                    (67, _) => Some(EditCommand::Copy),       // C
                    (88, _) => Some(EditCommand::Cut),        // X
                    (86, false) => Some(EditCommand::Paste),  // V
                    (86, true) => Some(EditCommand::PasteMatchStyle),
                    (65, _) => Some(EditCommand::SelectAll),  // A
                    (90, false) => Some(EditCommand::Undo),   // Z
                    (90, true) => Some(EditCommand::Redo),    // Shift+Z
                    (89, _) => Some(EditCommand::Redo),       // Y
                    _ => None,
                };
                if let Some(edit) = edit {
                    if let Some(frame) = browser
                        .and_then(|b| b.focused_frame().or_else(|| b.main_frame()))
                    {
                        match edit {
                            EditCommand::Copy => frame.copy(),
                            EditCommand::Cut => frame.cut(),
                            EditCommand::Paste => frame.paste(),
                            EditCommand::PasteMatchStyle => {
                                frame.paste_and_match_style()
                            }
                            EditCommand::SelectAll => frame.select_all(),
                            EditCommand::Undo => frame.undo(),
                            EditCommand::Redo => frame.redo(),
                        }
                    }
                    return 1;
                }
            }
            match event.windows_key_code {
                84 => {
                    post_command(Command::NewTab { url: None }, CmdSource::Internal);
                    1
                } // Ctrl/Cmd+T
                87 => { // Ctrl/Cmd+W
                    if let Some(id) = lock().active_id {
                        post_command(Command::CloseTab { id }, CmdSource::Internal);
                    }
                    1
                }
                68 => { // Ctrl/Cmd+D: toggle bookmark
                    post_command(Command::ToggleBookmark, CmdSource::Internal);
                    1
                }
                72 => { // Ctrl/Cmd+H: history page
                    post_command(
                        Command::NewTab {
                            url: Some("base://history".to_string()),
                        },
                        CmdSource::Internal,
                    );
                    1
                }
                70 => { // Ctrl/Cmd+F: find in page
                    open_find_bar();
                    1
                }
                74 => { // Ctrl/Cmd+J: downloads page
                    post_command(
                        Command::NewTab {
                            url: Some("base://downloads".to_string()),
                        },
                        CmdSource::Internal,
                    );
                    1
                }
                187 | 107 => { // Ctrl/Cmd+= / numpad+: zoom in
                    post_command(
                        Command::Zoom { action: "in".to_string() },
                        CmdSource::Internal,
                    );
                    1
                }
                189 | 109 => { // Ctrl/Cmd+-: zoom out
                    post_command(
                        Command::Zoom { action: "out".to_string() },
                        CmdSource::Internal,
                    );
                    1
                }
                48 | 96 => { // Ctrl/Cmd+0: zoom reset
                    post_command(
                        Command::Zoom { action: "reset".to_string() },
                        CmdSource::Internal,
                    );
                    1
                }
                76 => { // Ctrl/Cmd+L: focus address bar
                    let chrome = lock().chrome_view.clone();
                    if let Some(frame) = chrome.and_then(|v| v.browser()).and_then(|b| b.main_frame()) {
                        frame.execute_java_script(
                            Some(&CefString::from(
                                "document.getElementById('address').focus();\
                                 document.getElementById('address').select();",
                            )),
                            Some(&CefString::from("base://shell")),
                            0,
                        );
                    }
                    1
                }
                _ => 0,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Views delegates: window assembly + layout
// ---------------------------------------------------------------------------

wrap_browser_view_delegate! {
    struct ShellBrowserViewDelegate {
        role: Role,
    }

    impl ViewDelegate {
        fn preferred_size(&self, _view: Option<&mut View>) -> Size {
            match self.role {
                Role::Chrome => {
                    let (rows, find_open) = {
                        let sh = lock();
                        (sh.chrome_rows as i32, sh.find_open)
                    };
                    Size {
                        width: 1280,
                        height: CHROME_HEIGHT
                            + rows * 38
                            + if rows > 0 { 16 } else { 0 }
                            + if find_open { 46 } else { 0 },
                    }
                }
                Role::Sidebar => Size { width: SIDEBAR_WIDTH, height: 712 },
                Role::Tab(_) => Size { width: 1280, height: 712 },
            }
        }
    }

    impl BrowserViewDelegate {
        fn browser_runtime_style(&self) -> RuntimeStyle {
            RuntimeStyle::ALLOY
        }
    }
}

wrap_panel_delegate! {
    struct ShellPanelDelegate {
        width: i32,
        height: i32,
    }

    impl ViewDelegate {
        fn preferred_size(&self, _view: Option<&mut View>) -> Size {
            Size { width: self.width, height: self.height }
        }
    }
    impl PanelDelegate {}
}

wrap_window_delegate! {
    struct ShellWindowDelegate {}

    impl ViewDelegate {
        fn preferred_size(&self, _view: Option<&mut View>) -> Size {
            Size { width: 1280, height: 800 }
        }
    }

    impl PanelDelegate {}

    impl WindowDelegate {
        fn on_window_created(&self, window: Option<&mut Window>) {
            let Some(window) = window else { return };
            window.set_title(Some(&CefString::from("Base Shell")));

            let (chrome_view, sidebar_view, tab_views, active_id) = {
                let sh = lock();
                (
                    sh.chrome_view.clone(),
                    sh.sidebar_view.clone(),
                    sh.tabs.iter().map(|t| (t.id, t.view.clone())).collect::<Vec<_>>(),
                    sh.active_id,
                )
            };

            let stretch = AxisAlignment::from(sys::cef_axis_alignment_t::CEF_AXIS_ALIGNMENT_STRETCH);
            let v_settings = BoxLayoutSettings {
                horizontal: 0,
                cross_axis_alignment: stretch,
                ..Default::default()
            };
            let v_layout = window.set_to_box_layout(Some(&v_settings));

            if let Some(chrome) = &chrome_view {
                let mut v = View::from(chrome);
                window.add_child_view(Some(&mut v));
                if let Some(layout) = &v_layout {
                    layout.set_flex_for_view(Some(&mut v), 0);
                }
            }

            let mut main_delegate = ShellPanelDelegate::new(1280, 712);
            let Some(main_panel) = panel_create(Some(&mut main_delegate)) else {
                return;
            };
            let h_settings = BoxLayoutSettings {
                horizontal: 1,
                cross_axis_alignment: stretch,
                ..Default::default()
            };
            let h_layout = main_panel.set_to_box_layout(Some(&h_settings));

            let mut content_delegate = ShellPanelDelegate::new(1280, 712);
            let Some(content_panel) = panel_create(Some(&mut content_delegate)) else {
                return;
            };
            content_panel.set_to_fill_layout();
            for (id, view) in &tab_views {
                let mut v = View::from(view);
                content_panel.add_child_view(Some(&mut v));
                v.set_visible((Some(*id) == active_id) as i32);
            }
            {
                let mut v = View::from(&content_panel);
                main_panel.add_child_view(Some(&mut v));
                if let Some(layout) = &h_layout {
                    layout.set_flex_for_view(Some(&mut v), 1);
                }
            }
            if let Some(sidebar) = &sidebar_view {
                let mut v = View::from(sidebar);
                main_panel.add_child_view(Some(&mut v));
                v.set_visible(0);
                if let Some(layout) = &h_layout {
                    layout.set_flex_for_view(Some(&mut v), 0);
                }
            }
            {
                let mut v = View::from(&main_panel);
                window.add_child_view(Some(&mut v));
                if let Some(layout) = &v_layout {
                    layout.set_flex_for_view(Some(&mut v), 1);
                }
            }

            {
                let mut sh = lock();
                sh.content_panel = Some(content_panel);
                sh.window = Some(window.clone());
            }
            window.center_window(Some(&Size { width: 1280, height: 800 }));
            window.show();
            window.layout();
        }

        fn on_window_destroyed(&self, _window: Option<&mut Window>) {
            let mut sh = lock();
            sh.window = None;
            sh.content_panel = None;
        }

        fn can_close(&self, _window: Option<&mut Window>) -> i32 {
            1
        }

        fn window_runtime_style(&self) -> RuntimeStyle {
            RuntimeStyle::ALLOY
        }
    }
}

// ---------------------------------------------------------------------------
// base:// scheme: serves embedded shell UI pages
// ---------------------------------------------------------------------------

fn page_for_url(url: &str) -> Option<&'static [u8]> {
    // url like base://shell, base://launcher, base://sidebar, base://app/notes
    let rest = url.strip_prefix("base://")?;
    let host = rest.split('/').next().unwrap_or("");
    match host {
        "shell" => Some(include_bytes!("../ui/chrome.html")),
        "launcher" => Some(include_bytes!("../ui/launcher.html")),
        "sidebar" => Some(include_bytes!("../ui/sidebar.html")),
        "settings" => Some(include_bytes!("../ui/settings.html")),
        "playground" => Some(include_bytes!("../ui/playground.html")),
        "history" => Some(include_bytes!("../ui/history.html")),
        "bookmarks" => Some(include_bytes!("../ui/bookmarks.html")),
        "downloads" => Some(include_bytes!("../ui/downloads.html")),
        "store" => Some(include_bytes!("../ui/store.html")),
        "app" => Some(include_bytes!("../ui/app.html")),
        _ => None,
    }
}

wrap_resource_handler! {
    struct ShellResourceHandler {
        data: Arc<Vec<u8>>,
        offset: Arc<Mutex<usize>>,
    }

    impl ResourceHandler {
        fn open(
            &self,
            _request: Option<&mut Request>,
            handle_request: Option<&mut i32>,
            _callback: Option<&mut Callback>,
        ) -> i32 {
            if let Some(h) = handle_request {
                *h = 1;
            }
            1
        }

        fn response_headers(
            &self,
            response: Option<&mut Response>,
            response_length: Option<&mut i64>,
            _redirect_url: Option<&mut CefString>,
        ) {
            if let Some(response) = response {
                response.set_status(200);
                response.set_mime_type(Some(&CefString::from("text/html")));
                response.set_charset(Some(&CefString::from("utf-8")));
            }
            if let Some(len) = response_length {
                *len = self.data.len() as i64;
            }
        }

        fn read(
            &self,
            data_out: *mut u8,
            bytes_to_read: i32,
            bytes_read: Option<&mut i32>,
            _callback: Option<&mut ResourceReadCallback>,
        ) -> i32 {
            let mut offset = self.offset.lock().expect("offset mutex");
            let remaining = self.data.len().saturating_sub(*offset);
            if remaining == 0 {
                if let Some(br) = bytes_read {
                    *br = 0;
                }
                return 0;
            }
            let n = remaining.min(bytes_to_read.max(0) as usize);
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.data.as_ptr().add(*offset),
                    data_out,
                    n,
                );
            }
            *offset += n;
            if let Some(br) = bytes_read {
                *br = n as i32;
            }
            1
        }
    }
}

wrap_scheme_handler_factory! {
    struct ShellSchemeHandlerFactory;

    impl SchemeHandlerFactory {
        fn create(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _scheme_name: Option<&CefString>,
            request: Option<&mut Request>,
        ) -> Option<ResourceHandler> {
            let url = request
                .map(|r| CefString::from(&r.url()).to_string())
                .unwrap_or_default();
            let page = page_for_url(&url)?;
            Some(ShellResourceHandler::new(
                Arc::new(page.to_vec()),
                Arc::new(Mutex::new(0)),
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// App: browser + renderer process handlers
// ---------------------------------------------------------------------------

wrap_app! {
    pub struct ShellApp;

    impl App {
        fn on_register_custom_schemes(&self, registrar: Option<&mut SchemeRegistrar>) {
            if let Some(registrar) = registrar {
                let options = sys::cef_scheme_options_t::CEF_SCHEME_OPTION_STANDARD as i32
                    | sys::cef_scheme_options_t::CEF_SCHEME_OPTION_SECURE as i32
                    | sys::cef_scheme_options_t::CEF_SCHEME_OPTION_CORS_ENABLED as i32
                    | sys::cef_scheme_options_t::CEF_SCHEME_OPTION_FETCH_ENABLED as i32;
                registrar.add_custom_scheme(Some(&CefString::from("base")), options);
            }
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(ShellBrowserProcessHandler::new())
        }

    }
}

wrap_browser_process_handler! {
    struct ShellBrowserProcessHandler;

    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            // base:// scheme factory.
            let mut factory = ShellSchemeHandlerFactory::new();
            register_scheme_handler_factory(
                Some(&CefString::from("base")),
                None,
                Some(&mut factory),
            );

            // Chrome + sidebar + first tab views; the window delegate
            // assembles them into the layout on window creation.
            {
                let mut sh = lock();
                sh.chrome_view = make_browser_view(Role::Chrome, "base://shell");
                sh.sidebar_view = make_browser_view(Role::Sidebar, "base://sidebar");
            }
            let start_url = command_line_get_global()
                .and_then(|cl| {
                    let v = CefString::from(
                        &cl.switch_value(Some(&CefString::from("url"))),
                    )
                    .to_string();
                    if v.is_empty() { None } else { Some(v) }
                })
                .unwrap_or_else(|| LAUNCHER_URL.to_string());
            create_tab(&start_url, true);

            let mut delegate = ShellWindowDelegate::new();
            window_create_top_level(Some(&mut delegate));
        }
    }
}

// ---------------------------------------------------------------------------
// Entry points shared by the main binary and the helper binary
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
pub type Library = library_loader::LibraryLoader;
#[cfg(not(target_os = "macos"))]
pub struct Library;

pub fn load_cef(helper: bool) -> Library {
    #[cfg(target_os = "macos")]
    let library = {
        let loader = library_loader::LibraryLoader::new(&std::env::current_exe().unwrap(), helper);
        assert!(loader.load(), "failed to load CEF framework");
        loader
    };
    #[cfg(not(target_os = "macos"))]
    let library = {
        let _ = helper;
        Library
    };

    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);

    #[cfg(target_os = "macos")]
    if !helper {
        mac::setup_application();
    }

    library
}

pub fn run_main(main_args: &MainArgs, cmd_line: &CommandLine, sandbox_info: *mut u8) {
    let switch = CefString::from("type");
    let is_browser_process = cmd_line.has_switch(Some(&switch)) != 1;

    let mut app = ShellApp::new();
    let ret = execute_process(Some(main_args), Some(&mut app), sandbox_info);

    if is_browser_process {
        assert_eq!(ret, -1, "cannot execute browser process");
    } else {
        assert!(ret >= 0, "cannot execute non-browser process");
        return;
    }

    // Daemon supervision: ensure jm-daemon is up (spawn if needed,
    // unless JM_DAEMON_URL points remote) before the launcher opens.
    daemon::ensure_daemon();

    // Optional CDP endpoint for Agent operation / automated verification.
    let debug_port =
        CefString::from(&cmd_line.switch_value(Some(&CefString::from("remote-debugging-port"))))
            .to_string()
            .parse::<i32>()
            .unwrap_or(0);

    // Browser profile/cache lives in the per-user data dir (not
    // /tmp), so cookies/site data persist like a real browser and
    // everything user-owned is under one backup-able directory.
    let cache_path = daemon::data_dir().join("cef-cache");
    let _ = std::fs::create_dir_all(&cache_path);
    let no_sandbox = !cfg!(feature = "sandbox")
        || cmd_line.has_switch(Some(&CefString::from("no-sandbox"))) == 1;
    let settings = Settings {
        no_sandbox: no_sandbox as _,
        remote_debugging_port: debug_port,
        cache_path: CefString::from(cache_path.to_string_lossy().as_ref()),
        ..Default::default()
    };
    assert_eq!(
        initialize(
            Some(main_args),
            Some(&settings),
            Some(&mut app),
            sandbox_info,
        ),
        1,
        "CEF initialize failed"
    );

    #[cfg(target_os = "macos")]
    let _delegate = mac::setup_app_delegate();

    run_message_loop();
    shutdown();
    // Only the daemon this shell spawned is stopped; an externally
    // started or remote daemon keeps running.
    daemon::stop_spawned_daemon();
}

/// macOS dock-reopen / terminate hooks (called from mac.rs).
#[cfg(target_os = "macos")]
pub fn show_main_window() {
    if let Some(window) = lock().window.clone() {
        window.show();
        window.activate();
    }
}

#[cfg(target_os = "macos")]
pub fn is_closing() -> bool {
    lock().closing
}

#[cfg(target_os = "macos")]
pub fn close_all_browsers() {
    lock().closing = true;
    let browsers: Vec<Browser> = {
        let sh = lock();
        let mut v: Vec<Browser> = sh.tabs.iter().filter_map(|t| t.view.browser()).collect();
        if let Some(b) = sh.chrome_view.as_ref().and_then(|v| v.browser()) {
            v.push(b);
        }
        if let Some(b) = sh.sidebar_view.as_ref().and_then(|v| v.browser()) {
            v.push(b);
        }
        v
    };
    for browser in browsers {
        if let Some(host) = browser.host() {
            host.close_browser(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        base64_encode, next_zoom_percent, playground_path_allowed, resolve_input,
        zoom_level_for_percent,
    };

    #[test]
    fn zoom_steps_and_level() {
        assert_eq!(next_zoom_percent(100, "in"), 110);
        assert_eq!(next_zoom_percent(110, "in"), 125);
        assert_eq!(next_zoom_percent(500, "in"), 500);
        assert_eq!(next_zoom_percent(100, "out"), 90);
        assert_eq!(next_zoom_percent(25, "out"), 25);
        assert_eq!(next_zoom_percent(175, "reset"), 100);
        assert!(zoom_level_for_percent(100).abs() < 1e-9);
        assert!(zoom_level_for_percent(125) > 0.0);
        assert!(zoom_level_for_percent(50) < 0.0);
        // Round-trip: 1.2^level reproduces the percent.
        let level = zoom_level_for_percent(150);
        assert!((1.2f64.powf(level) * 100.0 - 150.0).abs() < 0.01);
    }

    #[test]
    fn playground_proxy_path_guard() {
        assert!(playground_path_allowed("notes", "/api/projects/notes/kv/a"));
        assert!(playground_path_allowed(
            "playground",
            "/api/projects/playground/jobs/x/runs?limit=5"
        ));
        assert!(playground_path_allowed("notes", "/api/ai/chat"));
        assert!(playground_path_allowed("notes", "/health"));
        // Cross-project, admin surfaces and token smuggling: denied.
        assert!(!playground_path_allowed("notes", "/api/projects/todo/kv/a"));
        assert!(!playground_path_allowed("notes", "/api/apps/import"));
        assert!(!playground_path_allowed("notes", "/api/jobs"));
        assert!(!playground_path_allowed(
            "notes",
            "/api/projects/notes/files/x?token=abc"
        ));
        assert!(!playground_path_allowed(
            "notes",
            "/api/projects/notes/../todo/kv"
        ));
    }

    #[test]
    fn base64_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode("你好".as_bytes()), "5L2g5aW9");
    }

    #[test]
    fn resolves_urls_and_searches() {
        assert_eq!(resolve_input("example.com"), "https://example.com");
        assert_eq!(resolve_input("https://a.b/c"), "https://a.b/c");
        assert_eq!(resolve_input("base://launcher"), "base://launcher");
        assert_eq!(resolve_input("localhost:3000"), "https://localhost:3000");
        assert!(resolve_input("hello world").contains("bing.com/search?q=hello%20world"));
        assert_eq!(resolve_input("  "), "base://launcher");
    }
}
