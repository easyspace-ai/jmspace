//! jm-headless: headless execution layer interface.
//!
//! Planned engine: Obscura (Rust headless browser, V8 + CDP + MCP)
//! for crawler jobs, scheduled tasks and app workers. This crate
//! currently defines only the job interface the daemon will submit
//! against, so the engine can be wired in (S4) without changing
//! callers. No real engine is linked yet.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobRequest {
    /// Owning project; results are written back to its isolated data.
    pub project: String,
    /// Job kind, e.g. "crawl", "worker".
    pub kind: String,
    pub payload: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobResult {
    pub ok: bool,
    pub output: serde_json::Value,
    pub log: Vec<String>,
}

#[derive(Debug)]
pub enum HeadlessError {
    /// Engine not wired in yet (pre-S4).
    NotImplemented,
    Engine(String),
}

impl std::fmt::Display for HeadlessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HeadlessError::NotImplemented => write!(f, "headless engine not implemented yet"),
            HeadlessError::Engine(msg) => write!(f, "headless engine error: {msg}"),
        }
    }
}

impl std::error::Error for HeadlessError {}

/// Synchronous job submission seam; the daemon will run this on its
/// task engine and persist results into the project database.
pub trait HeadlessEngine: Send + Sync {
    fn submit(&self, job: JobRequest) -> Result<JobResult, HeadlessError>;
}

/// Placeholder engine used until Obscura is integrated.
pub struct StubEngine;

impl HeadlessEngine for StubEngine {
    fn submit(&self, job: JobRequest) -> Result<JobResult, HeadlessError> {
        if !jm_contracts::valid_project_id(&job.project) {
            return Err(HeadlessError::Engine("invalid project id".into()));
        }
        Err(HeadlessError::NotImplemented)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_reports_not_implemented() {
        let job = JobRequest {
            project: "demo".into(),
            kind: "crawl".into(),
            payload: serde_json::json!({ "url": "https://example.com" }),
        };
        assert!(matches!(
            StubEngine.submit(job),
            Err(HeadlessError::NotImplemented)
        ));
    }
}
