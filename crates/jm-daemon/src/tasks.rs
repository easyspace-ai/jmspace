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
//! month day-of-week, numeric) evaluated in the job's IANA
//! `timezone` wall time (default: daemon system timezone,
//! `JM_TIMEZONE` env wins; pre-timezone jobs keep legacy UTC), or
//! a fixed interval in seconds. DST: a nonexistent wall time
//! (spring forward) is skipped that day; an ambiguous wall time
//! (fall back) fires once at its first occurrence. Failed runs
//! retry up to `max_retries` extra attempts with exponential
//! backoff (`retry_backoff_secs` doubling, capped 3600s); every
//! attempt is its own run record. Each attempt has a
//! `timeout_secs` budget (default 300): a timed-out attempt is
//! recorded failed and its slot released — the underlying work
//! is not forcibly killed (function jobs stay bounded by the
//! QuickJS deadline, crawl by HTTP timeouts), so a retry may
//! briefly overlap a zombie attempt. At most
//! `JM_MAX_CONCURRENT_JOBS` (default 4) jobs execute at once;
//! due jobs beyond capacity are deferred, not dropped, and a
//! manual run at capacity is refused with 429. Missed-run
//! policy: **skip, never catch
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
    JobSchedule, JobUpdateRequest, permission_granted, valid_project_id,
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
            timezone TEXT,
            max_retries INTEGER NOT NULL DEFAULT 0,
            retry_backoff_secs INTEGER NOT NULL DEFAULT 30,
            timeout_secs INTEGER NOT NULL DEFAULT 300,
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
            attempt INTEGER NOT NULL DEFAULT 1,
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
    // Columns added after first release: migrate in place so an
    // existing data dir keeps its jobs/runs. Legacy jobs have
    // timezone NULL = legacy UTC cron evaluation.
    for (table, column, ddl) in [
        (
            "jobs",
            "timezone",
            "ALTER TABLE jobs ADD COLUMN timezone TEXT",
        ),
        (
            "jobs",
            "max_retries",
            "ALTER TABLE jobs ADD COLUMN max_retries INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "jobs",
            "retry_backoff_secs",
            "ALTER TABLE jobs ADD COLUMN retry_backoff_secs INTEGER NOT NULL DEFAULT 30",
        ),
        (
            "jobs",
            "timeout_secs",
            "ALTER TABLE jobs ADD COLUMN timeout_secs INTEGER NOT NULL DEFAULT 300",
        ),
        (
            "job_runs",
            "attempt",
            "ALTER TABLE job_runs ADD COLUMN attempt INTEGER NOT NULL DEFAULT 1",
        ),
    ] {
        let exists: bool = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?1"),
                [column],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        if !exists {
            conn.execute(ddl, []).expect("migrate system.db column");
        }
    }
    conn
}

fn now_secs() -> i64 {
    (unix_millis() / 1000) as i64
}

// ---------------------------------------------------------------------------
// Cron (5-field, IANA timezone wall time) + interval scheduling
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

/// (year, month, day) -> days since epoch (inverse of
/// civil_from_days; Hinnant's days-from-civil).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub(crate) fn parse_timezone(name: &str) -> Result<jiff::tz::TimeZone, String> {
    jiff::tz::TimeZone::get(name.trim())
        .map_err(|_| format!("unknown IANA timezone {name:?} (e.g. Asia/Shanghai, UTC)"))
}

/// Default cron timezone for new jobs: JM_TIMEZONE env, else the
/// OS local timezone, else UTC.
pub(crate) fn default_timezone() -> String {
    if let Ok(v) = std::env::var("JM_TIMEZONE") {
        if parse_timezone(&v).is_ok() {
            return v.trim().to_string();
        }
        eprintln!("[tasks] ignoring invalid JM_TIMEZONE {v:?}");
    }
    jiff::tz::TimeZone::system()
        .iana_name()
        .unwrap_or("UTC")
        .to_string()
}

/// Fill in the default timezone for a cron schedule that did not
/// specify one (stored explicitly, so later system-tz changes do
/// not move existing jobs).
fn resolve_timezone(schedule: &JobSchedule) -> JobSchedule {
    let mut schedule = schedule.clone();
    if schedule.cron.is_some()
        && schedule
            .timezone
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .is_none()
    {
        schedule.timezone = Some(default_timezone());
    }
    schedule
}

impl CronExpr {
    /// `wall` is wall-clock seconds (local time read as if UTC),
    /// so the same field math serves UTC and any timezone.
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

impl CronExpr {
    /// Next fire strictly after UTC `ts`, matching cron fields
    /// against `tz` wall time. Nonexistent wall times (DST spring
    /// forward) never match that day; ambiguous wall times (fall
    /// back) resolve to their first occurrence, so a job fires
    /// once, not twice.
    pub(crate) fn next_after_tz(&self, tz: &jiff::tz::TimeZone, ts: i64) -> Option<i64> {
        if tz.iana_name() == Some("UTC") {
            return self.next_after(ts);
        }
        let local = jiff::Timestamp::from_second(ts)
            .ok()?
            .to_zoned_datetime(tz.clone());
        let dt = local.datetime();
        let wall_now = days_from_civil(dt.year() as i64, dt.month() as u32, dt.day() as u32)
            * 86_400
            + dt.hour() as i64 * 3600
            + dt.minute() as i64 * 60
            + dt.second() as i64;
        let mut wall = (wall_now.div_euclid(60) + 1) * 60;
        let limit = wall + 5 * 366 * 86_400;
        while wall <= limit {
            let days = wall.div_euclid(86_400);
            let secs = wall.rem_euclid(86_400);
            let (year, month, dom) = civil_from_days(days);
            let dow = (days + 4).rem_euclid(7) as usize;
            if !self.month[month as usize] {
                let (ny, nm) = if month == 12 {
                    (year + 1, 1)
                } else {
                    (year, month + 1)
                };
                wall = days_from_civil(ny, nm, 1) * 86_400;
                continue;
            }
            let dom_ok = self.dom[dom as usize];
            let dow_ok = self.dow[dow];
            let day_ok = if self.dom_restricted && self.dow_restricted {
                dom_ok || dow_ok
            } else {
                dom_ok && dow_ok
            };
            if !day_ok {
                wall = (days + 1) * 86_400;
                continue;
            }
            if !self.hour[(secs / 3600) as usize] {
                wall = days * 86_400 + (secs / 3600 + 1) * 3600;
                continue;
            }
            if !self.minute[(secs / 60 % 60) as usize] {
                wall += 60;
                continue;
            }
            let (y, m, d) = civil_from_days(days);
            let civil = jiff::civil::date(y as i16, m as i8, d as i8).at(
                (secs / 3600) as i8,
                (secs / 60 % 60) as i8,
                (secs % 60) as i8,
                0,
            );
            let ambiguous = tz.to_ambiguous_timestamp(civil);
            if matches!(ambiguous.offset(), jiff::tz::AmbiguousOffset::Gap { .. }) {
                // Spring-forward gap: this wall minute does not
                // exist; step past it (the job is skipped today
                // unless a later minute today also matches).
                wall += 60;
            } else {
                // Unambiguous, or fall-back fold: earlier() is the
                // first occurrence, so the job fires once.
                let utc = ambiguous.earlier().ok()?.as_second();
                if utc > ts {
                    return Some(utc);
                }
                wall += 60;
            }
        }
        None
    }
}

pub(crate) fn next_run_at(schedule: &JobSchedule, from: i64) -> Option<i64> {
    if let Some(interval) = schedule.interval_secs {
        return Some(from + interval as i64);
    }
    let cron = parse_cron(schedule.cron.as_deref()?).ok()?;
    // timezone None = legacy job created before timezone support:
    // keep its UTC evaluation. New jobs store an explicit zone.
    let tz = match schedule.timezone.as_deref() {
        Some(name) => parse_timezone(name).ok()?,
        None => jiff::tz::TimeZone::UTC,
    };
    cron.next_after_tz(&tz, from)
}

/// The next `count` fire times for a schedule (Console preview).
pub(crate) fn next_runs(schedule: &JobSchedule, from: i64, count: usize) -> Vec<i64> {
    let mut out = Vec::new();
    let mut cursor = from;
    for _ in 0..count {
        match next_run_at(schedule, cursor) {
            Some(next) => {
                out.push(next);
                cursor = next;
            }
            None => break,
        }
    }
    out
}

fn validate_schedule(schedule: &JobSchedule) -> Result<(), String> {
    if let Some(tz) = schedule.timezone.as_deref() {
        if !tz.trim().is_empty() {
            parse_timezone(tz)?;
        }
    }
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

pub(crate) const DEFAULT_RETRY_BACKOFF_SECS: u64 = 30;
pub(crate) const DEFAULT_TIMEOUT_SECS: u64 = 300;

pub(crate) fn validate_job_options(
    max_retries: u32,
    retry_backoff_secs: Option<u64>,
    timeout_secs: Option<u64>,
) -> Result<(), String> {
    if max_retries > 10 {
        return Err("max_retries must be 0..=10".into());
    }
    if let Some(b) = retry_backoff_secs {
        if b == 0 || b > 3600 {
            return Err("retry_backoff_secs must be 1..=3600".into());
        }
    }
    if let Some(t) = timeout_secs {
        if t == 0 || t > 3600 {
            return Err("timeout_secs must be 1..=3600".into());
        }
    }
    Ok(())
}

/// Delay before retry attempt `attempt + 1` after attempt
/// `attempt` failed: base doubling per attempt, capped at 3600s.
/// Deterministic (no jitter) so run history is predictable.
pub(crate) fn retry_delay_secs(job: &JobInfo, failed_attempt: u32) -> u64 {
    let shift = (failed_attempt - 1).min(16);
    job.retry_backoff_secs
        .saturating_mul(1u64 << shift)
        .min(3600)
}

/// Global cap on simultaneously executing jobs (manual +
/// scheduled). Due jobs beyond capacity defer to the next tick.
pub(crate) fn max_concurrent_jobs() -> usize {
    std::env::var("JM_MAX_CONCURRENT_JOBS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, 64))
        .unwrap_or(4)
}

pub(crate) enum ClaimError {
    AlreadyRunning,
    AtCapacity,
}

/// Claim an execution slot: the job must not already be running
/// and the global concurrency cap must not be reached.
pub(crate) fn try_claim(state: &AppState, job_id: &str) -> Result<(), ClaimError> {
    let mut running = state.running_jobs.lock().expect("running mutex");
    if running.contains(job_id) {
        return Err(ClaimError::AlreadyRunning);
    }
    if running.len() >= max_concurrent_jobs() {
        return Err(ClaimError::AtCapacity);
    }
    running.insert(job_id.to_string());
    Ok(())
}

pub(crate) fn release_claim(state: &AppState, job_id: &str) {
    state
        .running_jobs
        .lock()
        .expect("running mutex")
        .remove(job_id);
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
            timezone: row.get("timezone")?,
        },
        params: serde_json::from_str(&params_raw).unwrap_or(serde_json::Value::Null),
        enabled: row.get::<_, i64>("enabled")? != 0,
        max_retries: row.get::<_, i64>("max_retries")?.max(0) as u32,
        retry_backoff_secs: row.get::<_, i64>("retry_backoff_secs")?.max(1) as u64,
        timeout_secs: row.get::<_, i64>("timeout_secs")?.max(1) as u64,
        source: row.get("source")?,
        next_run_at: row.get("next_run_at")?,
        last_run_at: row.get("last_run_at")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

const JOB_COLUMNS: &str = "id, project, name, kind, params, cron, interval_secs, timezone, \
    max_retries, retry_backoff_secs, timeout_secs, enabled, \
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
        attempt: row.get::<_, i64>("attempt")?.max(1) as u32,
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
    // (kind, schedule, params, max_retries, backoff, timeout)
    type Desired = (String, JobSchedule, serde_json::Value, u32, u64, u64);
    let mut desired: HashMap<(String, String), Desired> = HashMap::new();
    for m in &manifests {
        if !permission_granted(&m.permissions, "tasks") {
            continue;
        }
        for sched in &m.schedules {
            let schedule = resolve_timezone(&JobSchedule {
                cron: sched.cron.clone(),
                interval_secs: sched.interval_secs,
                timezone: sched.timezone.clone(),
            });
            if let Err(e) = validate_job(&sched.name, &sched.kind, &schedule, &sched.params)
                .and_then(|()| {
                    validate_job_options(
                        sched.max_retries,
                        sched.retry_backoff_secs,
                        sched.timeout_secs,
                    )
                })
            {
                eprintln!(
                    "[tasks] manifest schedule {}/{} invalid: {e}",
                    m.id, sched.name
                );
                continue;
            }
            desired.insert(
                (m.id.clone(), sched.name.clone()),
                (
                    sched.kind.clone(),
                    schedule,
                    sched.params.clone(),
                    sched.max_retries,
                    sched
                        .retry_backoff_secs
                        .unwrap_or(DEFAULT_RETRY_BACKOFF_SECS),
                    sched.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS),
                ),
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
    for ((project, name), (kind, schedule, params, max_retries, backoff, timeout)) in &desired {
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
                     timezone, max_retries, retry_backoff_secs, timeout_secs, \
                     enabled, source, manifest_key, next_run_at, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, 'manifest', \
                     ?12, ?13, ?14, ?14)",
                    rusqlite::params![
                        id,
                        project,
                        name,
                        kind,
                        params.to_string(),
                        schedule.cron,
                        schedule.interval_secs.map(|v| v as i64),
                        schedule.timezone,
                        *max_retries as i64,
                        *backoff as i64,
                        *timeout as i64,
                        name,
                        next,
                        now
                    ],
                );
                eprintln!("[tasks] synced manifest job {project}/{name} ({kind})");
            }
            Some(job) => {
                let schedule_changed = job.schedule.cron != schedule.cron
                    || job.schedule.interval_secs != schedule.interval_secs
                    || job.schedule.timezone != schedule.timezone;
                let changed = schedule_changed
                    || job.kind != *kind
                    || job.params != *params
                    || job.max_retries != *max_retries
                    || job.retry_backoff_secs != *backoff
                    || job.timeout_secs != *timeout;
                if changed {
                    let next = if schedule_changed {
                        next_run_at(schedule, now)
                    } else {
                        job.next_run_at.or_else(|| next_run_at(schedule, now))
                    };
                    let _ = conn.execute(
                        "UPDATE jobs SET kind = ?1, params = ?2, cron = ?3, \
                         interval_secs = ?4, timezone = ?5, max_retries = ?6, \
                         retry_backoff_secs = ?7, timeout_secs = ?8, \
                         next_run_at = ?9, updated_at = ?10 WHERE id = ?11",
                        rusqlite::params![
                            kind,
                            params.to_string(),
                            schedule.cron,
                            schedule.interval_secs.map(|v| v as i64),
                            schedule.timezone,
                            *max_retries as i64,
                            *backoff as i64,
                            *timeout as i64,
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

/// Execute one firing, retrying failed attempts with exponential
/// backoff. Caller must hold a claim (try_claim) for the whole
/// firing, retries included. Returns the final attempt's record.
fn execute_job(state: &AppState, job: &JobInfo, trigger: &str) -> JobRunInfo {
    let max_attempts = job.max_retries + 1;
    let mut attempt = 1;
    loop {
        let run = execute_attempt(state, job, trigger, attempt);
        if run.status == "succeeded" || attempt >= max_attempts {
            crate::logs::emit(
                state,
                if run.status == "succeeded" {
                    "info"
                } else {
                    "error"
                },
                "task",
                Some(&job.project),
                format!(
                    "任务「{}」{}（{}，共 {} 次尝试）{}",
                    job.name,
                    if run.status == "succeeded" {
                        "运行成功"
                    } else {
                        "运行失败"
                    },
                    trigger,
                    attempt,
                    if run.error.is_empty() {
                        String::new()
                    } else {
                        format!("：{}", run.error)
                    }
                ),
                serde_json::json!({
                    "job_id": job.id, "job_name": job.name, "kind": job.kind,
                    "trigger": trigger, "status": run.status, "run_id": run.id,
                    "attempts": attempt,
                    "duration_secs": run.finished_at.unwrap_or(run.started_at) - run.started_at,
                }),
            );
            crate::messaging::emit_event(
                state,
                &job.project,
                if run.status == "succeeded" {
                    "task.succeeded"
                } else {
                    "task.failed"
                },
                serde_json::json!({
                    "job_id": job.id, "job_name": job.name, "kind": job.kind,
                    "trigger": trigger, "status": run.status, "run_id": run.id,
                    "attempts": attempt, "error": run.error,
                }),
            );
            return run;
        }
        let delay = retry_delay_secs(job, attempt);
        crate::logs::emit(
            state,
            "warn",
            "task",
            Some(&job.project),
            format!(
                "任务「{}」第 {attempt}/{max_attempts} 次尝试失败，{delay}s 后重试：{}",
                job.name, run.error
            ),
            serde_json::json!({
                "job_id": job.id, "run_id": run.id, "attempt": attempt,
                "retry_delay_secs": delay,
            }),
        );
        std::thread::sleep(std::time::Duration::from_secs(delay));
        attempt += 1;
    }
}

/// One attempt: its own run record, bounded by the job timeout.
/// The work runs on a worker thread; on timeout the attempt is
/// recorded failed and the slot released while the thread winds
/// down on its own bounds (QuickJS deadline / HTTP timeouts) —
/// it is not forcibly killed.
fn execute_attempt(state: &AppState, job: &JobInfo, trigger: &str, attempt: u32) -> JobRunInfo {
    let run_id = format!("run-{}-{}", unix_millis(), &random_hex(3));
    let started = now_secs();
    {
        let conn = state.system_db.lock().expect("system db mutex");
        let _ = conn.execute(
            "INSERT INTO job_runs (id, job_id, project, trigger_kind, attempt, status, started_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'running', ?6)",
            rusqlite::params![run_id, job.id, job.project, trigger, attempt, started],
        );
        let _ = conn.execute(
            "UPDATE jobs SET last_run_at = ?1 WHERE id = ?2",
            rusqlite::params![started, job.id],
        );
    }
    let (tx, rx) = std::sync::mpsc::channel();
    {
        let worker_state = state.clone();
        let worker_job = job.clone();
        std::thread::spawn(move || {
            let _ = tx.send(run_job_inner(&worker_state, &worker_job));
        });
    }
    let outcome = match rx.recv_timeout(std::time::Duration::from_secs(job.timeout_secs)) {
        Ok(outcome) => outcome,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err((
            format!(
                "任务超时：单次执行超过 {}s 上限（timeout_secs）",
                job.timeout_secs
            ),
            vec![format!(
                "attempt {attempt} timed out after {}s; worker thread not forcibly killed",
                job.timeout_secs
            )],
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err((
            "任务执行线程异常退出".to_string(),
            vec![format!("attempt {attempt} worker thread panicked")],
        )),
    };
    let finished = now_secs();
    let (status, mut log, result, error) = match outcome {
        Ok((log, result)) => ("succeeded", log, result, String::new()),
        Err((msg, log)) => ("failed", log, serde_json::Value::Null, msg),
    };
    if attempt > 1 || job.max_retries > 0 {
        log.insert(0, format!("attempt {attempt}/{}", job.max_retries + 1));
    }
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
             (SELECT id FROM job_runs WHERE job_id = ?1 ORDER BY started_at DESC, id DESC LIMIT 100)",
            [&job.id],
        );
    }
    JobRunInfo {
        id: run_id,
        job_id: job.id.clone(),
        project: job.project.clone(),
        trigger: trigger.to_string(),
        attempt,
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
    let manifest = state
        .effective_manifests()
        .into_iter()
        .find(|m| m.id == job.project);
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
            crate::upsert_doc(state, &job.project, &collection, &doc_id, &document)
                .map_err(|(_, Json(ApiError { error, .. }))| (error, log.clone()))?;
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
            // Claim a slot. Already running: skip this fire and
            // advance next_run_at (missed/overlapping fires are
            // never replayed). At capacity: defer — leave
            // next_run_at due so a later tick picks it up.
            match try_claim(&state, &job.id) {
                Ok(()) => {}
                Err(ClaimError::AlreadyRunning) => {
                    let conn = state.system_db.lock().expect("system db mutex");
                    let next = next_run_at(&job.schedule, now);
                    let _ = conn.execute(
                        "UPDATE jobs SET next_run_at = ?1, updated_at = ?2 WHERE id = ?3",
                        rusqlite::params![next, now, job.id],
                    );
                    continue;
                }
                Err(ClaimError::AtCapacity) => continue,
            }
            {
                let conn = state.system_db.lock().expect("system db mutex");
                let next = next_run_at(&job.schedule, now);
                let _ = conn.execute(
                    "UPDATE jobs SET next_run_at = ?1, updated_at = ?2 WHERE id = ?3",
                    rusqlite::params![next, now, job.id],
                );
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
                release_claim(&run_state, &job.id);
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
    validate_job_options(req.max_retries, req.retry_backoff_secs, req.timeout_secs)?;
    let schedule = resolve_timezone(&req.schedule);
    let now = now_secs();
    let id = format!("job-{}-{}", unix_millis(), &random_hex(3));
    let next = if req.enabled {
        next_run_at(&schedule, now)
    } else {
        None
    };
    let conn = state.system_db.lock().expect("system db mutex");
    conn.execute(
        "INSERT INTO jobs (id, project, name, kind, params, cron, interval_secs, timezone, \
         max_retries, retry_backoff_secs, timeout_secs, \
         enabled, source, next_run_at, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15)",
        rusqlite::params![
            id,
            project,
            req.name,
            req.kind,
            req.params.to_string(),
            schedule.cron,
            schedule.interval_secs.map(|v| v as i64),
            schedule.timezone,
            req.max_retries as i64,
            req.retry_backoff_secs.unwrap_or(DEFAULT_RETRY_BACKOFF_SECS) as i64,
            req.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS) as i64,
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
            format!("SELECT {JOB_COLUMNS} FROM jobs WHERE project = ?1 ORDER BY created_at, name"),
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
    let job =
        create_job(&state, &project, &req, "api").map_err(|e| err(StatusCode::BAD_REQUEST, &e))?;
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
                "running".into(),
                serde_json::json!(
                    state
                        .running_jobs
                        .lock()
                        .expect("running mutex")
                        .contains(&job.id)
                ),
            );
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
    Ok(Json(serde_json::json!({
        "jobs": out,
        "max_concurrent_jobs": max_concurrent_jobs(),
        "running_jobs": state.running_jobs.lock().expect("running mutex").len(),
        "default_timezone": default_timezone(),
    })))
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

/// Partial update (shared by REST PUT and Console). Manifest
/// jobs only accept `enabled`: the manifest owns the rest and a
/// sync would overwrite other edits anyway.
pub(crate) fn update_job(
    state: &AppState,
    project: &str,
    id: &str,
    req: &JobUpdateRequest,
) -> Result<JobInfo, (StatusCode, String)> {
    let now = now_secs();
    let conn = state.system_db.lock().expect("system db mutex");
    let job = get_job(&conn, project, id)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "job not found".to_string()))?;
    if job.source == "manifest"
        && (req.name.is_some()
            || req.kind.is_some()
            || req.schedule.is_some()
            || req.params.is_some()
            || req.max_retries.is_some()
            || req.retry_backoff_secs.is_some()
            || req.timeout_secs.is_some())
    {
        return Err((
            StatusCode::CONFLICT,
            "manifest 声明的任务请改 APP manifest（此处仅可启停）".into(),
        ));
    }
    let name = req.name.clone().unwrap_or_else(|| job.name.clone());
    let kind = req.kind.clone().unwrap_or_else(|| job.kind.clone());
    let schedule = match &req.schedule {
        Some(schedule) => resolve_timezone(schedule),
        None => job.schedule.clone(),
    };
    let params = req.params.clone().unwrap_or_else(|| job.params.clone());
    let enabled = req.enabled.unwrap_or(job.enabled);
    let max_retries = req.max_retries.unwrap_or(job.max_retries);
    let backoff = req.retry_backoff_secs.unwrap_or(job.retry_backoff_secs);
    let timeout = req.timeout_secs.unwrap_or(job.timeout_secs);
    validate_job(&name, &kind, &schedule, &params).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    validate_job_options(max_retries, Some(backoff), Some(timeout))
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let schedule_changed = req.schedule.is_some()
        && (schedule.cron != job.schedule.cron
            || schedule.interval_secs != job.schedule.interval_secs
            || schedule.timezone != job.schedule.timezone);
    let next = if !enabled {
        None
    } else if schedule_changed || !job.enabled {
        next_run_at(&schedule, now)
    } else {
        job.next_run_at.or_else(|| next_run_at(&schedule, now))
    };
    conn.execute(
        "UPDATE jobs SET name = ?1, kind = ?2, params = ?3, cron = ?4, interval_secs = ?5, \
         timezone = ?6, max_retries = ?7, retry_backoff_secs = ?8, timeout_secs = ?9, \
         enabled = ?10, next_run_at = ?11, updated_at = ?12 WHERE project = ?13 AND id = ?14",
        rusqlite::params![
            name,
            kind,
            params.to_string(),
            schedule.cron,
            schedule.interval_secs.map(|v| v as i64),
            schedule.timezone,
            max_retries as i64,
            backoff as i64,
            timeout as i64,
            enabled as i64,
            next,
            now,
            project,
            id
        ],
    )
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    get_job(&conn, project, id).ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "job vanished".to_string(),
        )
    })
}

pub(crate) async fn jobs_update(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Json(req): Json<JobUpdateRequest>,
) -> Result<Json<JobInfo>, (StatusCode, Json<ApiError>)> {
    update_job(&state, &project, &id, &req)
        .map(Json)
        .map_err(|(status, msg)| err(status, &msg))
}

#[derive(serde::Deserialize)]
pub(crate) struct PreviewRequest {
    pub(crate) schedule: JobSchedule,
    #[serde(default)]
    pub(crate) count: Option<usize>,
}

/// Next fire times for a schedule without saving it (Console
/// create/edit form preview; also useful to API clients).
pub(crate) async fn jobs_preview(
    Json(req): Json<PreviewRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    validate_schedule(&req.schedule).map_err(|e| err(StatusCode::BAD_REQUEST, &e))?;
    let schedule = resolve_timezone(&req.schedule);
    let count = req.count.unwrap_or(5).clamp(1, 20);
    Ok(Json(serde_json::json!({
        "timezone": schedule.timezone,
        "next_runs": next_runs(&schedule, now_secs(), count),
    })))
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
    match try_claim(&state, &job.id) {
        Ok(()) => {}
        Err(ClaimError::AlreadyRunning) => {
            return Err(err(StatusCode::CONFLICT, "job is already running"));
        }
        Err(ClaimError::AtCapacity) => {
            return Err(err(
                StatusCode::TOO_MANY_REQUESTS,
                &format!(
                    "task concurrency limit reached ({} running); retry later",
                    max_concurrent_jobs()
                ),
            ));
        }
    }
    let run_state = state.clone();
    let job_id = job.id.clone();
    let result = tokio::task::spawn_blocking(move || execute_job(&run_state, &job, "manual")).await;
    release_claim(&state, &job_id);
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
    pub(crate) limit: Option<i64>,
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
            "SELECT id, job_id, project, trigger_kind, attempt, status, started_at, finished_at, \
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
                interval_secs: None,
                timezone: None,
            })
            .is_ok()
        );
        assert!(
            validate_schedule(&JobSchedule {
                cron: Some("0 9 * * *".into()),
                interval_secs: Some(60),
                timezone: None,
            })
            .is_err()
        );
        assert!(
            validate_schedule(&JobSchedule {
                cron: None,
                interval_secs: Some(0),
                timezone: None,
            })
            .is_err()
        );
        assert_eq!(
            next_run_at(
                &JobSchedule {
                    cron: None,
                    interval_secs: Some(90),
                    timezone: None,
                },
                1000
            ),
            Some(1090)
        );
    }

    #[test]
    fn cron_timezone() {
        // T = 2026-12-31 21:00 UTC = 2027-01-01 05:00 Asia/Shanghai.
        // Daily 09:30 Shanghai -> 01:30 UTC same UTC day.
        let sched = JobSchedule {
            cron: Some("30 9 * * *".into()),
            interval_secs: None,
            timezone: Some("Asia/Shanghai".into()),
        };
        assert_eq!(next_run_at(&sched, T), Some(T + 4 * 3600 + 30 * 60));
        // Same cron in UTC is 12.5h later than the Shanghai fire.
        let utc = JobSchedule {
            timezone: Some("UTC".into()),
            ..sched.clone()
        };
        assert_eq!(next_run_at(&utc, T), Some(T + 12 * 3600 + 30 * 60));
        // Legacy None timezone keeps UTC evaluation.
        let legacy = JobSchedule {
            timezone: None,
            ..sched.clone()
        };
        assert_eq!(next_run_at(&legacy, T), next_run_at(&utc, T));
        // Preview sequence steps a day at a time.
        let runs = next_runs(&sched, T, 3);
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[1] - runs[0], 86_400);
        assert_eq!(runs[2] - runs[1], 86_400);
        // Invalid timezone rejected.
        assert!(
            validate_schedule(&JobSchedule {
                cron: Some("0 9 * * *".into()),
                interval_secs: None,
                timezone: Some("Mars/Olympus".into()),
            })
            .is_err()
        );
    }

    #[test]
    fn cron_dst() {
        let ny = |cron: &str| JobSchedule {
            cron: Some(cron.into()),
            interval_secs: None,
            timezone: Some("America/New_York".into()),
        };
        // Spring forward 2026-03-08: 02:30 does not exist, so a
        // daily 02:30 job skips to 2026-03-09 02:30 EDT (06:30 UTC).
        // From 2026-03-07 12:00 UTC.
        assert_eq!(
            next_run_at(&ny("30 2 * * *"), 1_772_884_800),
            Some(1_773_037_800)
        );
        // Fall back 2026-11-01: 01:30 occurs twice; fires once at
        // the first (EDT, 05:30 UTC), next is 2026-11-02 01:30 EST
        // (06:30 UTC) — no double fire in the repeated hour.
        let first = next_run_at(&ny("30 1 * * *"), 1_793_448_000).unwrap();
        assert_eq!(first, 1_793_511_000);
        assert_eq!(next_run_at(&ny("30 1 * * *"), first), Some(1_793_601_000));
    }

    #[test]
    fn retry_backoff_and_options() {
        let job = JobInfo {
            id: "j".into(),
            project: "p".into(),
            name: "n".into(),
            kind: "function".into(),
            schedule: JobSchedule {
                cron: None,
                interval_secs: Some(60),
                timezone: None,
            },
            params: serde_json::Value::Null,
            enabled: true,
            max_retries: 5,
            retry_backoff_secs: 30,
            timeout_secs: 300,
            source: "api".into(),
            next_run_at: None,
            last_run_at: None,
            created_at: 0,
            updated_at: 0,
        };
        // 30, 60, 120, 240, 480 … capped at 3600.
        assert_eq!(retry_delay_secs(&job, 1), 30);
        assert_eq!(retry_delay_secs(&job, 2), 60);
        assert_eq!(retry_delay_secs(&job, 3), 120);
        assert_eq!(retry_delay_secs(&job, 10), 3600);
        assert!(validate_job_options(10, Some(1), Some(3600)).is_ok());
        assert!(validate_job_options(11, None, None).is_err());
        assert!(validate_job_options(0, Some(0), None).is_err());
        assert!(validate_job_options(0, None, Some(3601)).is_err());
    }
}
