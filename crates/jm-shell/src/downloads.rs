//! Download manager state: records persisted in the data dir
//! (`downloads.json`), live CEF callbacks held host-side for
//! cancel. Files land in the system Downloads folder
//! (`JM_DOWNLOAD_DIR` overrides, mainly for tests; falls back
//! to `<data-dir>/downloads`). The downloads page only ever
//! references records by id — open/reveal use the host-side
//! path, so a page cannot make the shell open arbitrary files.

use cef::ImplDownloadItemCallback;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const RECORD_CAP: usize = 200;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub id: u64,
    pub filename: String,
    pub path: String,
    pub url: String,
    /// "in_progress" | "complete" | "canceled" | "interrupted"
    pub status: String,
    pub total_bytes: i64,
    pub received_bytes: i64,
    /// -1 when the total is unknown.
    pub percent: i32,
    pub speed_bps: i64,
    pub started_ms: u64,
    #[serde(default)]
    pub ended_ms: u64,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Where downloads are saved. `JM_DOWNLOAD_DIR` wins (tests);
/// otherwise ~/Downloads, created if needed; last resort is
/// `<data-dir>/downloads` (e.g. no HOME).
pub fn download_dir() -> PathBuf {
    if let Ok(p) = std::env::var("JM_DOWNLOAD_DIR") {
        if !p.trim().is_empty() {
            let dir = PathBuf::from(p);
            let _ = std::fs::create_dir_all(&dir);
            return dir;
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            let dir = PathBuf::from(home).join("Downloads");
            if std::fs::create_dir_all(&dir).is_ok() {
                return dir;
            }
        }
    }
    let dir = crate::daemon::data_dir().join("downloads");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Strip path separators / control chars from a suggested name
/// so a hostile server cannot write outside the download dir.
pub fn sanitize_filename(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches('.');
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() {
        "download".to_string()
    } else {
        cleaned
    }
}

/// Pick a non-clobbering path: `name.ext`, `name (1).ext`, …
pub fn unique_path(dir: &std::path::Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext) = match filename.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (filename.to_string(), String::new()),
    };
    for n in 1..1000 {
        let candidate = dir.join(format!("{stem} ({n}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem} ({}){ext}", now_ms()))
}

struct Store {
    path: PathBuf,
    records: Vec<DownloadRecord>,
    /// CEF download id -> our record id (live downloads only).
    live: HashMap<u32, u64>,
    /// Our record id -> CEF callback, for cancel.
    callbacks: HashMap<u64, cef::DownloadItemCallback>,
    next_id: u64,
    last_push_ms: u64,
}

impl Store {
    fn load(path: PathBuf) -> Self {
        let mut records: Vec<DownloadRecord> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        // A download left "in_progress" by a previous run will
        // never finish; surface it as interrupted, not spinning.
        for r in &mut records {
            if r.status == "in_progress" {
                r.status = "interrupted".to_string();
                if r.ended_ms == 0 {
                    r.ended_ms = r.started_ms;
                }
            }
        }
        let next_id = records.iter().map(|r| r.id).max().unwrap_or(0) + 1;
        Self {
            path,
            records,
            live: HashMap::new(),
            callbacks: HashMap::new(),
            next_id,
            last_push_ms: 0,
        }
    }

    fn save(&self) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(&self.records) {
            let tmp = self.path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &self.path);
            }
        }
    }
}

fn store() -> &'static Mutex<Store> {
    static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
    STORE.get_or_init(|| {
        Mutex::new(Store::load(
            crate::daemon::data_dir().join("downloads.json"),
        ))
    })
}

/// Register a starting download; returns (record id, full path
/// to hand to CEF's before-download callback).
pub fn begin(cef_id: u32, suggested_name: &str, url: &str) -> (u64, PathBuf) {
    let filename = sanitize_filename(suggested_name);
    let path = unique_path(&download_dir(), &filename);
    let mut s = store().lock().expect("downloads mutex");
    let id = s.next_id;
    s.next_id += 1;
    s.records.push(DownloadRecord {
        id,
        filename: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or(filename),
        path: path.to_string_lossy().into_owned(),
        url: url.to_string(),
        status: "in_progress".to_string(),
        total_bytes: -1,
        received_bytes: 0,
        percent: -1,
        speed_bps: 0,
        started_ms: now_ms(),
        ended_ms: 0,
    });
    if s.records.len() > RECORD_CAP {
        let excess = s.records.len() - RECORD_CAP;
        s.records.drain(..excess);
    }
    s.live.insert(cef_id, id);
    s.save();
    (id, path)
}

/// Apply a CEF progress update. Returns true when the UI
/// should be refreshed (status change, or throttled progress).
pub fn update(
    cef_id: u32,
    callback: Option<cef::DownloadItemCallback>,
    total: i64,
    received: i64,
    percent: i32,
    speed: i64,
    complete: bool,
    canceled: bool,
    interrupted: bool,
    full_path: &str,
) -> bool {
    let mut s = store().lock().expect("downloads mutex");
    let Some(&id) = s.live.get(&cef_id) else {
        return false;
    };
    if let Some(cb) = callback {
        s.callbacks.insert(id, cb);
    }
    let status = if complete {
        "complete"
    } else if canceled {
        "canceled"
    } else if interrupted {
        "interrupted"
    } else {
        "in_progress"
    };
    let finished = status != "in_progress";
    let mut changed = false;
    if let Some(r) = s.records.iter_mut().find(|r| r.id == id) {
        changed = r.status != status || r.percent != percent;
        r.status = status.to_string();
        r.total_bytes = total;
        r.received_bytes = received;
        r.percent = if complete { 100 } else { percent };
        r.speed_bps = speed;
        if !full_path.is_empty() {
            r.path = full_path.to_string();
        }
        if finished && r.ended_ms == 0 {
            r.ended_ms = now_ms();
        }
    }
    if finished {
        s.live.remove(&cef_id);
        s.callbacks.remove(&id);
        s.save();
        s.last_push_ms = now_ms();
        return true;
    }
    // Progress ticks arrive often; refresh UI at most ~4x/s.
    let now = now_ms();
    if changed && now.saturating_sub(s.last_push_ms) >= 250 {
        s.last_push_ms = now;
        return true;
    }
    false
}

pub fn records() -> Vec<DownloadRecord> {
    let s = store().lock().expect("downloads mutex");
    let mut out = s.records.clone();
    out.sort_by_key(|r| std::cmp::Reverse(r.started_ms));
    out
}

pub fn active_count() -> usize {
    let s = store().lock().expect("downloads mutex");
    s.records
        .iter()
        .filter(|r| r.status == "in_progress")
        .count()
}

pub fn cancel(id: u64) -> bool {
    let cb = {
        let s = store().lock().expect("downloads mutex");
        s.callbacks.get(&id).cloned()
    };
    match cb {
        Some(cb) => {
            cb.cancel();
            true
        }
        None => false,
    }
}

pub fn record_path(id: u64) -> Option<String> {
    let s = store().lock().expect("downloads mutex");
    s.records
        .iter()
        .find(|r| r.id == id)
        .map(|r| r.path.clone())
}

pub fn delete_record(id: u64) {
    let mut s = store().lock().expect("downloads mutex");
    // Deleting the record never deletes the file on disk.
    s.records.retain(|r| r.id != id);
    s.save();
}

pub fn clear_finished() {
    let mut s = store().lock().expect("downloads mutex");
    s.records.retain(|r| r.status == "in_progress");
    s.save();
}

/// Open a downloaded file with the OS default app.
pub fn open_path(path: &str) -> Result<(), String> {
    spawn_opener(path, false)
}

/// Reveal a downloaded file in the OS file manager.
pub fn reveal_path(path: &str) -> Result<(), String> {
    spawn_opener(path, true)
}

fn spawn_opener(path: &str, reveal: bool) -> Result<(), String> {
    if !std::path::Path::new(path).exists() {
        return Err("文件不存在（可能已被移动或删除）".to_string());
    }
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        if reveal {
            c.arg("-R");
        }
        c.arg(path);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        if reveal {
            c.arg(format!("/select,{path}"));
        } else {
            // `start` via cmd so file associations apply.
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "start", "", path]);
            c
        }
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut cmd = {
        let target = if reveal {
            std::path::Path::new(path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string())
        } else {
            path.to_string()
        };
        let mut c = std::process::Command::new("xdg-open");
        c.arg(target);
        c
    };
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("无法打开：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_blocks_traversal() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("..\\..\\evil.exe"), "evil.exe");
        assert_eq!(sanitize_filename(""), "download");
        assert_eq!(sanitize_filename("..."), "download");
        assert_eq!(sanitize_filename("a:b*c?.txt"), "a_b_c_.txt");
        assert_eq!(sanitize_filename("报告 2027.pdf"), "报告 2027.pdf");
    }

    #[test]
    fn unique_path_dedupes() {
        let dir = std::env::temp_dir().join(format!("jm-dl-test-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(unique_path(&dir, "a.txt"), dir.join("a.txt"));
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        assert_eq!(unique_path(&dir, "a.txt"), dir.join("a (1).txt"));
        std::fs::write(dir.join("a (1).txt"), b"x").unwrap();
        assert_eq!(unique_path(&dir, "a.txt"), dir.join("a (2).txt"));
        assert_eq!(unique_path(&dir, "noext"), dir.join("noext"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
