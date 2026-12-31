//! Task engine: scheduled jobs + run history.
//!
//! Jobs live in the daemon system store (`<data-dir>/system.db`),
//! separate from per-project data files, because scheduling is a
//! base capability, not app data. Two job kinds:
//!
//! - `function`: invoke a `base.schedule(name, handler)` handler
//!   from the app's `functions/*.js` in the QuickJS sandbox
//!   (see functions.rs). Params: `{"function": name, "payload": …}`.
//! - `crawl`: fetch a URL through jm-headless (HTTP engine: no JS)
//!   and write the extraction (title/text/links/tables) as a
//!   document into a collection. Params: `{"url", "collection"?,
//!   "doc_id"?, "append"?, "allowed_hosts"?, "allow_private"?}`.
//!   The target host must be allowlisted: the app manifest's
//!   `fetch_hosts` when the project is an app (job-level
//!   `allowed_hosts` may only narrow it), or the job declaration
//!   itself for master-created jobs in non-app projects. Private
//!   addresses are refused unless `allow_private` is explicitly
//!   set for an allowlisted local target (enforced in jm-headless).
//!
//! Jobs are created via the REST API (`tasks` permission) or
//! declared in the app manifest `schedules` list; manifest
//! declarations are synced idempotently (keyed by app id + name),
//! so editing the manifest adds/updates/removes jobs without a
//! daemon restart. Permissions are re-checked on every run: a
//! manifest that drops `tasks` (or `functions` /
//! `data.collections`) stops its jobs at the next run, and synced
//! jobs disappear when `tasks` is removed.
//!
//! Scheduling: standard 5-field cron (minute hour day-of-month
//! month day-of-week, numeric, evaluated in UTC) or a fixed
//! interval in seconds. Missed-run policy: **skip, never catch
//! up**. If the daemon was down (or a run overran) past one or
//! more fire times, the next run is computed from *now*; there is
//! no replay storm. Runs left `running` by a crash are marked
//! failed at startup. A job never overlaps itself: a due fire
//! while the previous run is still going is skipped the same way.

use crate::{AppState, err, random_hex, unix_millis};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use jm_contracts::{
    ApiError, JobCreateRequest, JobInfo, JobListResponse, JobRunInfo, JobRunListResponse,
    JobSchedule, permission_granted, valid_project_id,
};
use jm_headless::{HeadlessEngine, HttpEngine, JobRequest};
use rusqlite::{Connection, OptionalExtension};
use std::collections::HashMap;

pub(crate) fn init_system_db(data_dir: &std::path::Path) -> Connection {
    let _ = std::fs::create_dir_all(data_dir);
    let conn = Connection::open(data_dir.join("system.db")).expect("open system.db");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS jobs (
            id TEXT PRIMARY KEY,
            project TEXT NOT NULL,
            name TEXT NOT NULL,
            kind TEXT NOT NULL,
            params TEXT NOT NULL,
            cron TEXT,
            interval_secs INTEGER,
            enabled INTEGER NOT NULL DEFAULT 1,
            source TEXT NOT NULL DEFAULT 'api',
            manifest_key TEXT,
            next_run_at INTEGER,
            last_run_at INTEGER,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            UNIQUE(project, manifest_key)
        );
        CREATE INDEX IF NOT EXISTS idx_jobs_due ON jobs(enabled, next_run_at);
        CREATE INDEX IF NOT EXISTS idx_jobs_project ON jobs(project);
        CREATE TABLE IF NOT EXISTS job_runs (
            id TEXT PRIMARY KEY,
            job_id TEXT NOT NULL,
            project TEXT NOT NULL,
            trigger_kind TEXT NOT NULL,
            status TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            finished_at INTEGER,
            log TEXT NOT NULL DEFAULT '[]',
            result TEXT NOT NULL DEFAULT 'null',
            error TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_runs_job ON job_runs(job_id, started_at);
        CREATE TABLE IF NOT EXISTS app_approvals (
            app_id TEXT PRIMARY KEY,
            permissions TEXT NOT NULL DEFAULT '[]',
            approved_at INTEGER NOT NULL DEFAULT (unixepoch())
        );",
    )
    .expect("init system.db schema");
    conn
}

fn now_secs() -> i64 {
    (unix_millis() / 1000) as i64
}

// ---------------------------------------------------------------------------
// Cron (5-field, UTC) + interval scheduling
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct CronExpr {
    minute: [bool; 60],
    hour: [bool; 24],
    dom: [bool; 32],
    month: [bool; 13],
    dow: [bool; 7],
    dom_restricted: bool,
    dow_restricted: bool,
}

fn parse_cron_field(
    field: &str,
    min: u32,
    max: u32,
    out: &mut [bool],
    sunday_alias: bool,
) -> Result<(), String> {
    for part in field.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (
                r,
                s.parse::<u32>()
                    .ok()
                    .filter(|s| *s >= 1)
                    .ok_or_else(|| format!("bad cron step in {part:?}"))?,
            ),
            None => (part, 1),
        };
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            (
                a.parse::<u32>()
                    .map_err(|_| format!("bad cron value in {part:?}"))?,
                b.parse::<u32>()
                    .map_err(|_| format!("bad cron value in {part:?}"))?,
            )
        } else {
            let v = range
                .parse::<u32>()
                .map_err(|_| format!("bad cron value in {part:?}"))?;
            // "a/n" means a..max step n; plain "a" is just a.
            if part.contains('/') { (v, max) } else { (v, v) }
        };
        if lo < min || hi > max || lo > hi {
            return Err(format!("cron value out of range {min}-{max} in {part:?}"));
        }
        let mut v = lo;
        while v <= hi {
            let idx = if sunday_alias && v == 7 { 0 } else { v };
            out[idx as usize] = true;
            v += step;
        }
    }
    Ok(())
}

pub(crate) fn parse_cron(expr: &str) -> Result<CronExpr, String> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "cron expression must have 5 fields (minute hour day month weekday), got {expr:?}"
        ));
    }
    let mut cron = CronExpr {
        minute: [false; 60],
        hour: [false; 24],
        dom: [false; 32],
        month: [false; 13],
        dow: [false; 7],
        dom_restricted: fields[2] != "*",
        dow_restricted: fields[4] != "*",
    };
    parse_cron_field(fields[0], 0, 59, &mut cron.minute, false)?;
    parse_cron_field(fields[1], 0, 23, &mut cron.hour, false)?;
    parse_cron_field(fields[2], 1, 31, &mut cron.dom, false)?;
    parse_cron_field(fields[3], 1, 12, &mut cron.month, false)?;
    parse_cron_field(fields[4], 0, 7, &mut cron.dow, true)?;
    Ok(cron)
}

/// Days since epoch -> (year, month, day). Howard Hinnant's
/// civil-from-days algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

impl CronExpr {
    fn matches(&self, ts: i64) -> bool {
        let days = ts.div_euclid(86_400);
        let secs = ts.rem_euclid(86_400);
        let (_, month, dom) = civil_from_days(days);
        // 1970-01-01 was a Thursday; dow 0 = Sunday.
        let dow = (days + 4).rem_euclid(7) as usize;
        if !self.minute[(secs / 60 % 60) as usize]
            || !self.hour[(secs / 3600) as usize]
            || !self.month[month as usize]
        {
            return false;
        }
        let dom_ok = self.dom[dom as usize];
        let dow_ok = self.dow[dow];
        // Standard cron: when both dom and dow are restricted,
        // either matching fires.
        if self.dom_restricted && self.dow_restricted {
            dom_ok || dow_ok
        } else {
            dom_ok && dow_ok
        }
    }

    /// Next fire time strictly after `ts` (minute resolution).
    pub(crate) fn next_after(&self, ts: i64) -> Option<i64> {
        let mut candidate = (ts.div_euclid(60) + 1) * 60;
        // Search up to ~5 years (covers Feb 29 cycles).
        let limit = candidate + 5 * 366 * 86_400;
        while candidate <= limit {
            if self.matches(candidate) {
                return Some(candidate);
            }
            candidate += 60;
        }
        None
    }
}

pub(crate) fn next_run_at(schedule: &JobSchedule, from: i64) -> Option<i64> {
    if let Some(interval) = schedule.interval_secs {
        return Some(from + interval as i64);
    }
    let cron = schedule.cron.as_deref()?;
    parse_cron(cron).ok()?.next_after(from)
}

fn validate_schedule(schedule: &JobSchedule) -> Result<(), String> {
    match (&schedule.cron, schedule.interval_secs) {
        (Some(_), Some(_)) => Err("schedule: set cron or interval_secs, not both".into()),
        (None, None) => Err("schedule: cron or interval_secs is required".into()),
        (Some(cron), None) => parse_cron(cron).map(|_| ()),
        (None, Some(interval)) => {
            if interval == 0 || interval > 31 * 86_400 {
                Err("schedule.interval_secs must be 1..=2678400".into())
            } else {
                Ok(())
            }
        }
    }
}

pub(crate) fn validate_job(
    name: &str,
    kind: &str,
    schedule: &JobSchedule,
    params: &serde_json::Value,
) -> Result<(), String> {
    if name.trim().is_empty() || name.chars().count() > 100 {
        return Err("job name must be 1..=100 chars".into());
    }
    validate_schedule(schedule)?;
    if !params.is_object() && !params.is_null() {
        return Err("job params must be a JSON object".into());
    }
    match kind {
        "function" => {
            let f = params
                .get("function")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            if f.is_none() {
                return Err(
                    "function job params.function (base.schedule handler name) is required".into(),
                );
            }
            Ok(())
        }
        "crawl" => {
            let url = params
                .get("url")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            if url.is_none() {
                return Err("crawl job params.url is required".into());
            }
            if let Some(c) = params.get("collection").and_then(|v| v.as_str()) {
                if !valid_project_id(c) {
                    return Err("crawl job params.collection is invalid".into());
                }
            }
            Ok(())
        }
        other => Err(format!("unknown job kind {other:?} (function | crawl)")),
    }
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

fn job_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<JobInfo> {
    let params_raw: String = row.get("params")?;
    Ok(JobInfo {
        id: row.get("id")?,
        project: row.get("project")?,
        name: row.get("name")?,
        kind: row.get("kind")?,
        schedule: JobSchedule {
            cron: row.get("cron")?,
            interval_secs: row
                .get::<_, Option<i64>>("interval_secs")?
                .map(|v| v as u64),
        },
        params: serde_json::from_str(&params_raw).unwrap_or(serde_json::Value::Null),
        enabled: row.get::<_, i64>("enabled")? != 0,
        source: row.get("source")?,
        next_run_at: row.get("next_run_at")?,
        last_run_at: row.get("last_run_at")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

const JOB_COLUMNS: &str = "id, project, name, kind, params, cron, interval_secs, enabled, \
    source, next_run_at, last_run_at, created_at, updated_at";

fn get_job(conn: &Connection, project: &str, id: &str) -> Option<JobInfo> {
    conn.query_row(
        &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE project = ?1 AND id = ?2"),
        rusqlite::params![project, id],
        job_from_row,
    )
    .optional()
    .ok()
    .flatten()
}

fn run_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<JobRunInfo> {
    let log_raw: String = row.get("log")?;
    let result_raw: String = row.get("result")?;
    Ok(JobRunInfo {
        id: row.get("id")?,
        job_id: row.get("job_id")?,
        project: row.get("project")?,
        trigger: row.get("trigger_kind")?,
        status: row.get("status")?,
        started_at: row.get("started_at")?,
        finished_at: row.get("finished_at")?,
        log: serde_json::from_str(&log_raw).unwrap_or_default(),
        result: serde_json::from_str(&result_raw).unwrap_or(serde_json::Value::Null),
        error: row.get("error")?,
    })
}

// ---------------------------------------------------------------------------
// Manifest schedule sync
// ---------------------------------------------------------------------------

/// Sync manifest-declared schedules into the job store. Only apps
/// declaring `tasks` get synced jobs; removing the permission (or
/// the declaration) deletes the synced job. Schedule changes
/// recompute next_run_at; unchanged declarations keep it, so the
/// 5s sync loop never pushes a fire time around.
pub(crate) fn sync_manifest_jobs(state: &AppState) {
    let manifests = state.effective_manifests();
    let mut desired: HashMap<(String, String), (String, JobSchedule, serde_json::Value)> =
        HashMap::new();
    for m in &manifests {
        if !permission_granted(&m.permissions, "tasks") {
            continue;
        }
        for sched in &m.schedules {
            let schedule = JobSchedule {
                cron: sched.cron.clone(),
                interval_secs: sched.interval_secs,
            };
            if let Err(e) = validate_job(&sched.name, &sched.kind, &schedule, &sched.params) {
                eprintln!(
                    "[tasks] manifest schedule {}/{} invalid: {e}",
                    m.id, sched.name
                );
                continue;
            }
            desired.insert(
                (m.id.clone(), sched.name.clone()),
                (sched.kind.clone(), schedule, sched.params.clone()),
            );
        }
    }
    let now = now_secs();
    let conn = state.system_db.lock().expect("system db mutex");
    // Delete synced jobs whose declaration disappeared.
    let existing: Vec<(String, String, String)> = {
        let mut stmt = match conn
            .prepare("SELECT id, project, manifest_key FROM jobs WHERE source = 'manifest'")
        {
            Ok(s) => s,
            Err(_) => return,
        };
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        });
        match rows {
            Ok(rows) => rows.flatten().collect(),
            Err(_) => return,
        }
    };
    for (id, project, key) in &existing {
        if !desired.contains_key(&(project.clone(), key.clone())) {
            let _ = conn.execute("DELETE FROM job_runs WHERE job_id = ?1", [id]);
            let _ = conn.execute("DELETE FROM jobs WHERE id = ?1", [id]);
            eprintln!("[tasks] removed manifest job {project}/{key}");
        }
    }
    for ((project, name), (kind, schedule, params)) in &desired {
        let current = conn
            .query_row(
                &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE project = ?1 AND manifest_key = ?2"),
                rusqlite::params![project, name],
                job_from_row,
            )
            .optional()
            .ok()
            .flatten();
        match current {
            None => {
                let id = format!("job-{}-{}", unix_millis(), &random_hex(3));
                let next = next_run_at(schedule, now);
                let _ = conn.execute(
                    "INSERT INTO jobs (id, project, name, kind, params, cron, interval_secs, \
                     enabled, source, manifest_key, next_run_at, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, 'manifest', ?8, ?9, ?10, ?10)",
                    rusqlite::params![
                        id,
                        project,
                        name,
                        kind,
                        params.to_string(),
                        schedule.cron,
                        schedule.interval_secs.map(|v| v as i64),
                        name,
                        next,
                        now
                    ],
                );
                eprintln!("[tasks] synced manifest job {project}/{name} ({kind})");
            }
            Some(job) => {
                let schedule_changed = job.schedule.cron != schedule.cron
                    || job.schedule.interval_secs != schedule.interval_secs;
                let changed = schedule_changed || job.kind != *kind || job.params != *params;
                if changed {
                    let next = if schedule_changed {
                        next_run_at(schedule, now)
                    } else {
                        job.next_run_at.or_else(|| next_run_at(schedule, now))
                    };
                    let _ = conn.execute(
                        "UPDATE jobs SET kind = ?1, params = ?2, cron = ?3, \
                         interval_secs = ?4, next_run_at = ?5, updated_at = ?6 WHERE id = ?7",
                        rusqlite::params![
                            kind,
                            params.to_string(),
                            schedule.cron,
                            schedule.interval_secs.map(|v| v as i64),
                            next,
                            now,
                            job.id
                        ],
                    );
                }
            }
        }
    }
}

/// Startup recovery: runs orphaned by a crash are failed, and
/// overdue jobs are rescheduled from now (missed runs skipped).
pub(crate) fn recover(state: &AppState) {
    let now = now_secs();
    let conn = state.system_db.lock().expect("system db mutex");
    let _ = conn.execute(
        "UPDATE job_runs SET status = 'failed', finished_at = ?1, \
         error = 'daemon restarted during run' WHERE status = 'running'",
        [now],
    );
    let overdue: Vec<JobInfo> = {
        let mut stmt = match conn.prepare(&format!(
            "SELECT {JOB_COLUMNS} FROM jobs WHERE enabled = 1 AND \
             (next_run_at IS NULL OR next_run_at <= ?1)"
        )) {
            Ok(s) => s,
            Err(_) => return,
        };
        let rows = stmt.query_map([now], job_from_row);
        match rows {
            Ok(rows) => rows.flatten().collect(),
            Err(_) => return,
        }
    };
    for job in overdue {
        let next = next_run_at(&job.schedule, now);
        let _ = conn.execute(
            "UPDATE jobs SET next_run_at = ?1, updated_at = ?2 WHERE id = ?3",
            rusqlite::params![next, now, job.id],
        );
    }
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

fn execute_job(state: &AppState, job: &JobInfo, trigger: &str) -> JobRunInfo {
    let run_id = format!("run-{}-{}", unix_millis(), &random_hex(3));
    let started = now_secs();
    {
        let conn = state.system_db.lock().expect("system db mutex");
        let _ = conn.execute(
            "INSERT INTO job_runs (id, job_id, project, trigger_kind, status, started_at) \
             VALUES (?1, ?2, ?3, ?4, 'running', ?5)",
            rusqlite::params![run_id, job.id, job.project, trigger, started],
        );
        let _ = conn.execute(
            "UPDATE jobs SET last_run_at = ?1 WHERE id = ?2",
            rusqlite::params![started, job.id],
        );
    }
    let outcome = run_job_inner(state, job);
    let finished = now_secs();
    let (status, log, result, error) = match outcome {
        Ok((log, result)) => ("succeeded", log, result, String::new()),
        Err((msg, log)) => ("failed", log, serde_json::Value::Null, msg),
    };
    {
        let conn = state.system_db.lock().expect("system db mutex");
        let _ = conn.execute(
            "UPDATE job_runs SET status = ?1, finished_at = ?2, log = ?3, result = ?4, \
             error = ?5 WHERE id = ?6",
            rusqlite::params![
                status,
                finished,
                serde_json::to_string(&log).unwrap_or_else(|_| "[]".into()),
                result.to_string(),
                error,
                run_id
            ],
        );
        // Prune run history per job (keep newest 100).
        let _ = conn.execute(
            "DELETE FROM job_runs WHERE job_id = ?1 AND id NOT IN \
             (SELECT id FROM job_runs WHERE job_id = ?1 ORDER BY started_at DESC LIMIT 100)",
            [&job.id],
        );
    }
    JobRunInfo {
        id: run_id,
        job_id: job.id.clone(),
        project: job.project.clone(),
        trigger: trigger.to_string(),
        status: status.to_string(),
        started_at: started,
        finished_at: Some(finished),
        log,
        result,
        error,
    }
}

fn run_job_inner(
    state: &AppState,
    job: &JobInfo,
) -> Result<(Vec<String>, serde_json::Value), (String, Vec<String>)> {
    // Permission re-check against the current manifest on every run.
    let manifest = state.effective_manifests().into_iter().find(|m| m.id == job.project);
    if let Some(m) = &manifest {
        if !permission_granted(&m.permissions, "tasks") {
            return Err((
                "permission tasks not declared in app manifest".into(),
                Vec::new(),
            ));
        }
    }
    match job.kind.as_str() {
        "function" => {
            let Some(manifest) = manifest else {
                return Err((format!("app {} not found", job.project), Vec::new()));
            };
            if !permission_granted(&manifest.permissions, "functions") {
                return Err((
                    "permission functions not declared in app manifest".into(),
                    Vec::new(),
                ));
            }
            let name = job
                .params
                .get("function")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let payload = job
                .params
                .get("payload")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let mut log = vec![format!("function job: base.schedule handler {name:?}")];
            match crate::functions::run_scheduled_function(state, &manifest, &name, &payload) {
                Ok(outcome) => {
                    log.extend(outcome.logs);
                    Ok((log, outcome.result))
                }
                Err((msg, logs)) => {
                    log.extend(logs);
                    Err((msg, log))
                }
            }
        }
        "crawl" => {
            if let Some(m) = &manifest {
                if !permission_granted(&m.permissions, "data.collections") {
                    return Err((
                        "permission data.collections not declared in app manifest".into(),
                        Vec::new(),
                    ));
                }
            }
            let url = job
                .params
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            // Allowlist: manifest fetch_hosts for apps (job list may
            // only narrow); job declaration for non-app projects.
            let job_hosts: Vec<String> = job
                .params
                .get("allowed_hosts")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let allowed_hosts: Vec<String> = match &manifest {
                Some(m) => {
                    let manifest_hosts: Vec<String> = m
                        .fetch_hosts
                        .iter()
                        .map(|h| h.trim().to_ascii_lowercase())
                        .collect();
                    if job_hosts.is_empty() {
                        manifest_hosts
                    } else {
                        // Narrowing only: every job-declared host
                        // must already be in the manifest list.
                        let host_of = |h: &str| {
                            h.rsplit_once(':')
                                .filter(|(_, p)| {
                                    !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())
                                })
                                .map(|(host, _)| host.to_string())
                                .unwrap_or_else(|| h.to_string())
                        };
                        for h in &job_hosts {
                            let bare = host_of(h);
                            if !manifest_hosts
                                .iter()
                                .any(|mh| mh == h || host_of(mh) == bare)
                            {
                                return Err((
                                    format!("crawl host {h} not declared in manifest fetch_hosts"),
                                    Vec::new(),
                                ));
                            }
                        }
                        job_hosts
                    }
                }
                None => job_hosts,
            };
            let allow_private = job
                .params
                .get("allow_private")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let engine = HttpEngine::default();
            let result = engine
                .submit(JobRequest {
                    project: job.project.clone(),
                    kind: "crawl".into(),
                    payload: serde_json::json!({
                        "url": url,
                        "allowed_hosts": allowed_hosts,
                        "allow_private": allow_private,
                    }),
                })
                .map_err(|e| (e.to_string(), Vec::new()))?;
            let mut log = result.log;
            let collection = job
                .params
                .get("collection")
                .and_then(|v| v.as_str())
                .filter(|s| valid_project_id(s))
                .unwrap_or("crawl_results")
                .to_string();
            let append = job
                .params
                .get("append")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let doc_id = job
                .params
                .get("doc_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if append {
                        format!("{}-{}", job.id, unix_millis())
                    } else {
                        job.id.clone()
                    }
                });
            let mut document = result.output.clone();
            if let Some(obj) = document.as_object_mut() {
                obj.insert("id".into(), serde_json::json!(doc_id));
                obj.insert("job_id".into(), serde_json::json!(job.id));
                obj.insert("fetched_at".into(), serde_json::json!(now_secs()));
            }
            let raw = document.to_string();
            state
                .with_db(&job.project, |conn| {
                    conn.execute(
                        "INSERT INTO documents (collection, id, doc) VALUES (?1, ?2, ?3) \
                         ON CONFLICT(collection, id) DO UPDATE SET doc = ?3, \
                         updated_at = unixepoch()",
                        rusqlite::params![collection, doc_id, raw],
                    )
                    .map_err(|e| e.to_string())?;
                    Ok(())
                })
                .map_err(|(_, Json(ApiError { error }))| (error, log.clone()))?;
            let links = document["links"].as_array().map(|a| a.len()).unwrap_or(0);
            let tables = document["tables"].as_array().map(|a| a.len()).unwrap_or(0);
            let rows: usize = document["tables"]
                .as_array()
                .map(|ts| {
                    ts.iter()
                        .map(|t| t["rows"].as_array().map(|r| r.len()).unwrap_or(0))
                        .sum()
                })
                .unwrap_or(0);
            log.push(format!(
                "wrote collection {collection} doc {doc_id} (links={links} tables={tables} rows={rows})"
            ));
            Ok((
                log,
                serde_json::json!({
                    "collection": collection,
                    "doc_id": doc_id,
                    "title": document["title"],
                    "final_url": document["final_url"],
                    "links": links,
                    "tables": tables,
                    "rows": rows,
                }),
            ))
        }
        other => Err((format!("unknown job kind {other}"), Vec::new())),
    }
}

// ---------------------------------------------------------------------------
// Scheduler loop
// ---------------------------------------------------------------------------

pub(crate) async fn scheduler_loop(state: AppState) {
    let mut tick: u64 = 0;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        tick += 1;
        if tick % 5 == 1 {
            let sync_state = state.clone();
            let _ = tokio::task::spawn_blocking(move || sync_manifest_jobs(&sync_state)).await;
        }
        let now = now_secs();
        let due: Vec<JobInfo> = {
            let conn = state.system_db.lock().expect("system db mutex");
            let mut stmt = match conn.prepare(&format!(
                "SELECT {JOB_COLUMNS} FROM jobs WHERE enabled = 1 AND next_run_at <= ?1"
            )) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let rows = stmt.query_map([now], job_from_row);
            match rows {
                Ok(rows) => rows.flatten().collect(),
                Err(_) => continue,
            }
        };
        for job in due {
            // Claim: skip if already running; advance next_run_at
            // from now either way (missed/overlapping fires are
            // skipped, never replayed).
            let claimed = {
                let mut running = state.running_jobs.lock().expect("running mutex");
                if running.contains(&job.id) {
                    false
                } else {
                    running.insert(job.id.clone());
                    true
                }
            };
            {
                let conn = state.system_db.lock().expect("system db mutex");
                let next = next_run_at(&job.schedule, now);
                let _ = conn.execute(
                    "UPDATE jobs SET next_run_at = ?1, updated_at = ?2 WHERE id = ?3",
                    rusqlite::params![next, now, job.id],
                );
            }
            if !claimed {
                continue;
            }
            let run_state = state.clone();
            tokio::task::spawn_blocking(move || {
                let run = execute_job(&run_state, &job, "schedule");
                if run.status == "failed" {
                    eprintln!(
                        "[tasks] job {}/{} failed: {}",
                        job.project, job.name, run.error
                    );
                }
                run_state
                    .running_jobs
                    .lock()
                    .expect("running mutex")
                    .remove(&job.id);
            });
        }
    }
}

// ---------------------------------------------------------------------------
// REST API (auth: data_auth maps jobs -> tasks permission)
// ---------------------------------------------------------------------------

/// Create a job row (shared by REST create and MCP approval).
/// `source` is "api" for REST/app-created, "mcp" for jobs an
/// external AI proposed and the user approved.
pub(crate) fn create_job(
    state: &AppState,
    project: &str,
    req: &JobCreateRequest,
    source: &str,
) -> Result<JobInfo, String> {
    if !valid_project_id(project) {
        return Err("invalid project id".into());
    }
    validate_job(&req.name, &req.kind, &req.schedule, &req.params)?;
    let now = now_secs();
    let id = format!("job-{}-{}", unix_millis(), &random_hex(3));
    let next = if req.enabled {
        next_run_at(&req.schedule, now)
    } else {
        None
    };
    let conn = state.system_db.lock().expect("system db mutex");
    conn.execute(
        "INSERT INTO jobs (id, project, name, kind, params, cron, interval_secs, \
         enabled, source, next_run_at, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
        rusqlite::params![
            id,
            project,
            req.name,
            req.kind,
            req.params.to_string(),
            req.schedule.cron,
            req.schedule.interval_secs.map(|v| v as i64),
            req.enabled as i64,
            source,
            next,
            now
        ],
    )
    .map_err(|e| e.to_string())?;
    get_job(&conn, project, &id).ok_or_else(|| "job vanished".to_string())
}

/// Jobs for one project, or all projects when `project` is None
/// (MCP list_tasks / settings).
pub(crate) fn list_jobs(state: &AppState, project: Option<&str>) -> Result<Vec<JobInfo>, String> {
    let conn = state.system_db.lock().expect("system db mutex");
    let (sql, params): (String, Vec<String>) = match project {
        Some(p) => (
            format!(
                "SELECT {JOB_COLUMNS} FROM jobs WHERE project = ?1 ORDER BY created_at, name"
            ),
            vec![p.to_string()],
        ),
        None => (
            format!("SELECT {JOB_COLUMNS} FROM jobs ORDER BY project, created_at, name"),
            Vec::new(),
        ),
    };
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let jobs = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), job_from_row)
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(jobs)
}

pub(crate) async fn jobs_create(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(req): Json<JobCreateRequest>,
) -> Result<(StatusCode, Json<JobInfo>), (StatusCode, Json<ApiError>)> {
    let job = create_job(&state, &project, &req, "api")
        .map_err(|e| err(StatusCode::BAD_REQUEST, &e))?;
    Ok((StatusCode::CREATED, Json(job)))
}

pub(crate) async fn jobs_list(
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Result<Json<JobListResponse>, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(&project) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
    }
    let conn = state.system_db.lock().expect("system db mutex");
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {JOB_COLUMNS} FROM jobs WHERE project = ?1 ORDER BY created_at, name"
        ))
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let jobs = stmt
        .query_map([&project], job_from_row)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(JobListResponse { project, jobs }))
}

/// `GET /api/jobs` (master only): every job across projects with
/// its most recent run status, for the shell settings page's
/// read-only task list. App tokens keep using the per-project
/// routes; this cross-project view is a base-admin surface.
pub(crate) async fn jobs_all(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    let conn = state.system_db.lock().expect("system db mutex");
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {JOB_COLUMNS} FROM jobs ORDER BY project, created_at, name"
        ))
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let jobs = stmt
        .query_map([], job_from_row)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let mut out = Vec::with_capacity(jobs.len());
    for job in jobs {
        let last: Option<(String, String)> = conn
            .query_row(
                "SELECT status, error FROM job_runs WHERE job_id = ?1 \
                 ORDER BY started_at DESC LIMIT 1",
                [&job.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let mut value = serde_json::to_value(&job).unwrap_or_default();
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "last_run_status".into(),
                last.as_ref()
                    .map(|(s, _)| serde_json::Value::String(s.clone()))
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "last_run_error".into(),
                serde_json::Value::String(last.map(|(_, e)| e).unwrap_or_default()),
            );
        }
        out.push(value);
    }
    Ok(Json(serde_json::json!({ "jobs": out })))
}

pub(crate) async fn jobs_get(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Result<Json<JobInfo>, (StatusCode, Json<ApiError>)> {
    let conn = state.system_db.lock().expect("system db mutex");
    get_job(&conn, &project, &id)
        .map(Json)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "job not found"))
}

pub(crate) async fn jobs_delete(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    let conn = state.system_db.lock().expect("system db mutex");
    let deleted = conn
        .execute(
            "DELETE FROM jobs WHERE project = ?1 AND id = ?2",
            rusqlite::params![project, id],
        )
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    if deleted == 0 {
        return Err(err(StatusCode::NOT_FOUND, "job not found"));
    }
    let _ = conn.execute("DELETE FROM job_runs WHERE job_id = ?1", [&id]);
    Ok(StatusCode::NO_CONTENT)
}

/// Run now (synchronously; returns the finished run record).
pub(crate) async fn jobs_run(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Result<Json<JobRunInfo>, (StatusCode, Json<ApiError>)> {
    let job = {
        let conn = state.system_db.lock().expect("system db mutex");
        get_job(&conn, &project, &id).ok_or_else(|| err(StatusCode::NOT_FOUND, "job not found"))?
    };
    {
        let mut running = state.running_jobs.lock().expect("running mutex");
        if running.contains(&job.id) {
            return Err(err(StatusCode::CONFLICT, "job is already running"));
        }
        running.insert(job.id.clone());
    }
    let run_state = state.clone();
    let job_id = job.id.clone();
    let result = tokio::task::spawn_blocking(move || execute_job(&run_state, &job, "manual")).await;
    state
        .running_jobs
        .lock()
        .expect("running mutex")
        .remove(&job_id);
    match result {
        Ok(run) => Ok(Json(run)),
        Err(e) => Err(err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("job execution failure: {e}"),
        )),
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct RunsQuery {
    limit: Option<i64>,
}

pub(crate) async fn jobs_runs(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Query(query): Query<RunsQuery>,
) -> Result<Json<JobRunListResponse>, (StatusCode, Json<ApiError>)> {
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let conn = state.system_db.lock().expect("system db mutex");
    if get_job(&conn, &project, &id).is_none() {
        return Err(err(StatusCode::NOT_FOUND, "job not found"));
    }
    let mut stmt = conn
        .prepare(
            "SELECT id, job_id, project, trigger_kind, status, started_at, finished_at, \
             log, result, error FROM job_runs WHERE job_id = ?1 \
             ORDER BY started_at DESC, id DESC LIMIT ?2",
        )
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let runs = stmt
        .query_map(rusqlite::params![id, limit], run_from_row)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(JobRunListResponse {
        project,
        job_id: id,
        runs,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-12-31 21:00:00 UTC = Thursday.
    const T: i64 = 1_798_750_800;

    #[test]
    fn civil_conversion() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(T.div_euclid(86_400)), (2026, 12, 31));
    }

    #[test]
    fn cron_next() {
        // Every minute.
        let c = parse_cron("* * * * *").unwrap();
        assert_eq!(c.next_after(T), Some(T + 60));
        // Daily 09:30 UTC: next is 2027-01-01 09:30.
        let c = parse_cron("30 9 * * *").unwrap();
        assert_eq!(c.next_after(T), Some(T + 12 * 3600 + 30 * 60));
        // Weekday-only (Mon-Fri) 09:00: 2026-12-31 Thu 21:00 ->
        // Fri 2027-01-01 09:00.
        let c = parse_cron("0 9 * * 1-5").unwrap();
        assert_eq!(c.next_after(T), Some(T + 12 * 3600));
        // Step + list.
        let c = parse_cron("*/15 9,18 * * *").unwrap();
        assert_eq!(c.next_after(T), Some(T + 12 * 3600));
        // dom/dow OR rule: 1st of month OR Monday, at 00:00.
        // From Thu 2026-12-31 21:00 -> Fri 2027-01-01 00:00 (dom).
        let c = parse_cron("0 0 1 * 1").unwrap();
        assert_eq!(c.next_after(T), Some(T + 3 * 3600));
        // Sunday as 7 == 0. Next Sunday 2027-01-03 00:00.
        let c = parse_cron("0 0 * * 7").unwrap();
        assert_eq!(c.next_after(T), Some(T + 51 * 3600));
        // Feb 29.
        let c = parse_cron("0 0 29 2 *").unwrap();
        let next = c.next_after(T).unwrap();
        assert_eq!(civil_from_days(next.div_euclid(86_400)), (2028, 2, 29));
    }

    #[test]
    fn cron_parse_errors() {
        for bad in [
            "* * * *",
            "61 * * * *",
            "* 24 * * *",
            "*/0 * * * *",
            "a b c d e",
            "5-2 * * * *",
        ] {
            assert!(parse_cron(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn schedule_validation() {
        assert!(
            validate_schedule(&JobSchedule {
                cron: Some("0 9 * * *".into()),
                interval_secs: None
            })
            .is_ok()
        );
        assert!(
            validate_schedule(&JobSchedule {
                cron: Some("0 9 * * *".into()),
                interval_secs: Some(60)
            })
            .is_err()
        );
        assert!(
            validate_schedule(&JobSchedule {
                cron: None,
                interval_secs: Some(0)
            })
            .is_err()
        );
        assert_eq!(
            next_run_at(
                &JobSchedule {
                    cron: None,
                    interval_secs: Some(90)
                },
                1000
            ),
            Some(1090)
        );
    }
}
