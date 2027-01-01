//! Browser history + bookmarks, persisted in the data dir
//! (`browser.json`). Web pages only: `base://` shell pages and
//! hosted APP origins (`<app>.localhost`) are never recorded —
//! the launcher's recent-use list covers APPs, this covers the
//! open web. No incognito mode; the history page offers explicit
//! per-entry delete and clear-all instead.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const HISTORY_CAP: usize = 2000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub url: String,
    #[serde(default)]
    pub title: String,
    pub last_visit_ms: u64,
    pub visit_count: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Bookmark {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub title: String,
    /// One folder level; empty = unfiled.
    #[serde(default)]
    pub folder: String,
    pub created_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BrowserData {
    #[serde(default)]
    pub history: Vec<HistoryEntry>,
    #[serde(default)]
    pub bookmarks: Vec<Bookmark>,
    /// Per-site zoom percent (host -> percent, 100 = default;
    /// default entries are removed instead of stored).
    #[serde(default)]
    pub zoom: std::collections::HashMap<String, u32>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Only real web pages enter history/bookmarks. APP origins and
/// shell pages are excluded so web history stays distinct from
/// launcher recent-use.
/// Lowercase host (no port/userinfo) of an http(s) URL.
pub fn host_of(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

pub fn recordable(url: &str) -> bool {
    match host_of(url) {
        Some(host) => !host.ends_with(".localhost"),
        None => false,
    }
}

/// Remembered zoom percent for a URL's host (100 = default).
/// Applies to APP origins too — zoom is a display preference,
/// not browsing history.
pub fn zoom_percent(url: &str) -> u32 {
    let Some(host) = host_of(url) else { return 100 };
    with(|s| s.data.zoom.get(&host).copied().unwrap_or(100))
}

pub fn set_zoom_percent(url: &str, percent: u32) {
    let Some(host) = host_of(url) else { return };
    with(|s| {
        if percent == 100 {
            s.data.zoom.remove(&host);
        } else {
            s.data.zoom.insert(host, percent);
        }
        s.save();
    });
}

struct Store {
    path: PathBuf,
    data: BrowserData,
}

impl Store {
    fn load(path: PathBuf) -> Self {
        let data = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self { path, data }
    }

    fn save(&self) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(&self.data) {
            // Atomic-ish: write temp then rename over.
            let tmp = self.path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &self.path);
            }
        }
    }
}

fn store() -> &'static Mutex<Store> {
    static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(Store::load(crate::daemon::data_dir().join("browser.json"))))
}

fn with<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    let mut s = store().lock().expect("browser store mutex");
    f(&mut s)
}

pub fn record_visit(url: &str, title: &str) {
    if !recordable(url) {
        return;
    }
    with(|s| {
        if let Some(e) = s.data.history.iter_mut().find(|e| e.url == url) {
            e.visit_count += 1;
            e.last_visit_ms = now_ms();
            if !title.is_empty() {
                e.title = title.to_string();
            }
        } else {
            s.data.history.push(HistoryEntry {
                url: url.to_string(),
                title: title.to_string(),
                last_visit_ms: now_ms(),
                visit_count: 1,
            });
        }
        if s.data.history.len() > HISTORY_CAP {
            s.data
                .history
                .sort_by_key(|e| std::cmp::Reverse(e.last_visit_ms));
            s.data.history.truncate(HISTORY_CAP);
        }
        s.save();
    });
}

/// Title often arrives after the URL; patch the entry in place
/// without counting a new visit.
pub fn update_title(url: &str, title: &str) {
    if !recordable(url) || title.is_empty() {
        return;
    }
    with(|s| {
        if let Some(e) = s.data.history.iter_mut().find(|e| e.url == url) {
            if e.title != title {
                e.title = title.to_string();
                s.save();
            }
        }
        if let Some(b) = s.data.bookmarks.iter_mut().find(|b| b.url == url) {
            if b.title.is_empty() {
                b.title = title.to_string();
                s.save();
            }
        }
    });
}

pub fn history() -> Vec<HistoryEntry> {
    with(|s| {
        let mut h = s.data.history.clone();
        h.sort_by_key(|e| std::cmp::Reverse(e.last_visit_ms));
        h
    })
}

pub fn delete_history(url: &str) {
    with(|s| {
        s.data.history.retain(|e| e.url != url);
        s.save();
    });
}

pub fn clear_history() {
    with(|s| {
        s.data.history.clear();
        s.save();
    });
}

pub fn bookmarks() -> Vec<Bookmark> {
    with(|s| s.data.bookmarks.clone())
}

pub fn is_bookmarked(url: &str) -> bool {
    with(|s| s.data.bookmarks.iter().any(|b| b.url == url))
}

/// Star toggle for the active tab. Returns the new state.
pub fn toggle_bookmark(url: &str, title: &str) -> bool {
    if !recordable(url) {
        return false;
    }
    with(|s| {
        if s.data.bookmarks.iter().any(|b| b.url == url) {
            s.data.bookmarks.retain(|b| b.url != url);
            s.save();
            false
        } else {
            s.data.bookmarks.push(Bookmark {
                id: format!("bm-{}", now_ms()),
                url: url.to_string(),
                title: title.to_string(),
                folder: String::new(),
                created_ms: now_ms(),
            });
            s.save();
            true
        }
    })
}

pub fn add_bookmark(url: &str, title: &str, folder: &str) -> Result<(), String> {
    if !recordable(url) {
        return Err("只能收藏 http(s) 网页".into());
    }
    with(|s| {
        if s.data.bookmarks.iter().any(|b| b.url == url) {
            return Err("该网址已在书签中".into());
        }
        s.data.bookmarks.push(Bookmark {
            id: format!("bm-{}-{}", now_ms(), s.data.bookmarks.len()),
            url: url.to_string(),
            title: title.trim().to_string(),
            folder: folder.trim().to_string(),
            created_ms: now_ms(),
        });
        s.save();
        Ok(())
    })
}

pub fn update_bookmark(id: &str, title: &str, url: &str, folder: &str) -> Result<(), String> {
    if !recordable(url) {
        return Err("只能收藏 http(s) 网页".into());
    }
    with(|s| {
        let Some(b) = s.data.bookmarks.iter_mut().find(|b| b.id == id) else {
            return Err("书签不存在".into());
        };
        b.title = title.trim().to_string();
        b.url = url.to_string();
        b.folder = folder.trim().to_string();
        s.save();
        Ok(())
    })
}

pub fn delete_bookmark(id: &str) {
    with(|s| {
        s.data.bookmarks.retain(|b| b.id != id);
        s.save();
    });
}

/// Address-bar suggestions: bookmarks first, then history,
/// matched on title/URL (case-insensitive substring). Empty
/// query yields the most recent/frequent entries.
pub fn suggest(query: &str, limit: usize) -> Vec<serde_json::Value> {
    let q = query.trim().to_ascii_lowercase();
    let matches = |title: &str, url: &str| {
        q.is_empty()
            || title.to_ascii_lowercase().contains(&q)
            || url.to_ascii_lowercase().contains(&q)
    };
    with(|s| {
        let mut out: Vec<serde_json::Value> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for b in &s.data.bookmarks {
            if matches(&b.title, &b.url) && !seen.contains(&b.url) {
                seen.push(b.url.clone());
                out.push(serde_json::json!({
                    "url": b.url, "title": b.title, "kind": "bookmark",
                    "folder": b.folder, "visit_count": 0,
                }));
            }
        }
        let mut hist: Vec<&HistoryEntry> = s
            .data
            .history
            .iter()
            .filter(|e| matches(&e.title, &e.url))
            .collect();
        hist.sort_by_key(|e| std::cmp::Reverse((e.visit_count, e.last_visit_ms)));
        for e in hist {
            if !seen.contains(&e.url) {
                seen.push(e.url.clone());
                out.push(serde_json::json!({
                    "url": e.url, "title": e.title, "kind": "history",
                    "folder": "", "visit_count": e.visit_count,
                }));
            }
        }
        out.truncate(limit);
        out
    })
}

/// Test seam: load/save round-trip against an explicit path.
#[cfg(test)]
fn round_trip(path: &std::path::Path) -> BrowserData {
    let mut s = Store::load(path.to_path_buf());
    s.data.history.push(HistoryEntry {
        url: "https://example.com/".into(),
        title: "Example".into(),
        last_visit_ms: 1,
        visit_count: 2,
    });
    s.save();
    Store::load(path.to_path_buf()).data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recordable_excludes_shell_and_apps() {
        assert!(recordable("https://example.com/a"));
        assert!(recordable("http://127.0.0.1:8899/page"));
        assert!(!recordable("base://launcher"));
        assert!(!recordable("http://bitable.localhost:8787/"));
        assert!(!recordable("about:blank"));
        assert!(!recordable("https://"));
    }

    #[test]
    fn persistence_round_trip() {
        let dir = std::env::temp_dir().join(format!("jm-browsing-test-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let data = round_trip(&dir.join("browser.json"));
        assert_eq!(data.history.len(), 1);
        assert_eq!(data.history[0].visit_count, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
