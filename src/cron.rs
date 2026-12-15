//! Scheduled prompts.
//!
//! A cron job is a prompt plus a schedule. Jobs live in
//! `$D_AGENT_HOME/cron.json`, so a profile keeps its own automation. Any surface
//! can run them: `cron tick` runs what is due once, `cron daemon` keeps a
//! scheduler alive, and `cron run <name>` fires one job immediately.
//!
//! Scheduled turns use the normal [`crate::Agent`] loop, which means they use
//! the same tools, persistence and learning review as an interactive turn. A
//! job therefore leaves the agent smarter, not just busier.

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveTime, TimeZone};
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::util::{atomic_write, new_id, now_rfc3339};

/// A lock older than this is assumed to belong to a dead process.
pub const CRON_LOCK_STALE_SECS: i64 = 6 * 3_600;

/// Per-job lock so a slow run is never started twice by a daemon or by an
/// overlapping `cron tick`. The file names the job, its pid and the time it
/// started; stale locks are reclaimed instead of blocking forever.
pub struct JobLock {
    path: PathBuf,
}

impl JobLock {
    pub fn acquire(dir: &Path, job_id: &str) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let safe: String = job_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let path = dir.join(format!("{safe}.lock"));
        if path.exists() {
            let stale = std::fs::read_to_string(&path)
                .ok()
                .and_then(|body| {
                    let stamp = body.lines().next()?.trim();
                    DateTime::parse_from_rfc3339(stamp).ok()
                })
                .map(|started| {
                    Local::now().signed_duration_since(started)
                        > ChronoDuration::seconds(CRON_LOCK_STALE_SECS)
                })
                .unwrap_or(true);
            if !stale {
                bail!("already running (lock: {})", path.display());
            }
            let _ = std::fs::remove_file(&path);
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("creating lock {}", path.display()))?;
        writeln!(file, "{}\n{}", now_rfc3339(), std::process::id())?;
        Ok(Self { path })
    }
}

impl Drop for JobLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum CronSchedule {
    /// Fire every N seconds.
    Every { secs: u64 },
    /// Fire once a day at a local `HH:MM`.
    Daily { at: String },
    /// Five-field cron expression (`minute hour dom month dow`).
    Cron { expr: String },
}

impl CronSchedule {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Every { secs } => {
                if *secs == 0 {
                    bail!("--every must be at least 1 second");
                }
                Ok(())
            }
            Self::Daily { at } => parse_daily(at).map(|_| ()),
            Self::Cron { expr } => CronExpr::parse(expr).map(|_| ()),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Every { secs } => {
                if *secs % 3_600 == 0 {
                    format!("every {}h", secs / 3_600)
                } else if *secs % 60 == 0 {
                    format!("every {}m", secs / 60)
                } else {
                    format!("every {secs}s")
                }
            }
            Self::Daily { at } => format!("daily at {at}"),
            Self::Cron { expr } => format!("cron {expr}"),
        }
    }
}

/// Parsed five-field cron expression (`minute hour dom month dow`).
#[derive(Debug, Clone)]
pub struct CronExpr {
    minutes: Vec<bool>,
    hours: Vec<bool>,
    dom: Vec<bool>,
    months: Vec<bool>,
    dow: Vec<bool>,
    dom_star: bool,
    dow_star: bool,
}

fn parse_cron_field(
    field: &str,
    min: u32,
    max: u32,
    normalize_sunday: bool,
) -> Result<(Vec<bool>, bool)> {
    let size = (max - min + 1) as usize;
    let mut values = vec![false; size];
    let star = field.trim() == "*";
    for part in field.split(',') {
        let part = part.trim();
        if part.is_empty() {
            bail!("empty cron field component in '{field}'");
        }
        let (range, step) = match part.split_once('/') {
            Some((range, step_raw)) => {
                let step: u32 = step_raw
                    .parse()
                    .map_err(|_| anyhow!("invalid cron step '{step_raw}'"))?;
                if step == 0 {
                    bail!("cron step must be at least 1");
                }
                (range, step)
            }
            None => (part, 1),
        };
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            let lo: u32 = a.parse().map_err(|_| anyhow!("invalid cron value '{a}'"))?;
            let hi: u32 = b.parse().map_err(|_| anyhow!("invalid cron value '{b}'"))?;
            (lo, hi)
        } else {
            let value: u32 = range
                .parse()
                .map_err(|_| anyhow!("invalid cron value '{range}'"))?;
            (value, value)
        };
        if lo < min || hi > max || lo > hi {
            bail!("cron value out of range {min}-{max}: '{part}'");
        }
        let mut value = lo;
        while value <= hi {
            let normalized = if normalize_sunday && value == 7 {
                0
            } else {
                value
            };
            if normalized >= min && normalized < min + size as u32 {
                values[(normalized - min) as usize] = true;
            }
            value += step;
        }
    }
    Ok((values, star))
}

impl CronExpr {
    pub fn parse(expr: &str) -> Result<Self> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            bail!(
                "cron expression needs 5 fields (minute hour day-of-month month day-of-week): '{expr}'"
            );
        }
        let (minutes, _) = parse_cron_field(fields[0], 0, 59, false)?;
        let (hours, _) = parse_cron_field(fields[1], 0, 23, false)?;
        let (dom, dom_star) = parse_cron_field(fields[2], 1, 31, false)?;
        let (months, _) = parse_cron_field(fields[3], 1, 12, false)?;
        let (dow_raw, dow_star) = parse_cron_field(fields[4], 0, 7, true)?;
        let mut dow = vec![false; 7];
        for (index, present) in dow_raw.iter().enumerate() {
            if *present {
                dow[index % 7] = true;
            }
        }
        Ok(Self {
            minutes,
            hours,
            dom,
            months,
            dow,
            dom_star,
            dow_star,
        })
    }

    pub fn matches(&self, now: &DateTime<Local>) -> bool {
        use chrono::{Datelike, Timelike};
        if !self.minutes[now.minute() as usize]
            || !self.hours[now.hour() as usize]
            || !self.months[(now.month() - 1) as usize]
        {
            return false;
        }
        let dom_match = self.dom[(now.day() - 1) as usize];
        let dow_match = self.dow[now.weekday().num_days_from_sunday() as usize];
        if self.dom_star && self.dow_star {
            true
        } else if self.dom_star {
            dow_match
        } else if self.dow_star {
            dom_match
        } else {
            dom_match || dow_match
        }
    }

    /// First matching minute strictly after `now`, scanning up to a year.
    pub fn next_after(&self, now: DateTime<Local>) -> Option<DateTime<Local>> {
        use chrono::Timelike;
        let mut cursor = now.with_second(0)?.with_nanosecond(0)? + ChronoDuration::minutes(1);
        for _ in 0..527_040 {
            if self.matches(&cursor) {
                return Some(cursor);
            }
            cursor += ChronoDuration::minutes(1);
        }
        None
    }
}

/// Parses a 24-hour `HH:MM` wall-clock time.
pub fn parse_daily(at: &str) -> Result<NaiveTime> {
    NaiveTime::parse_from_str(at.trim(), "%H:%M")
        .map_err(|_| anyhow!("invalid --at '{}': use HH:MM in 24-hour time", at.trim()))
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronJob {
    pub id: String,
    pub name: String,
    pub prompt: String,
    pub schedule: CronSchedule,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub cwd: String,
    pub created_at: String,
    #[serde(default)]
    pub last_run: Option<String>,
    #[serde(default)]
    pub last_status: Option<String>,
    #[serde(default)]
    pub last_session: Option<String>,
    /// Optional result delivery target: `telegram:<chat_id>`,
    /// `webhook:<url>`, or `stdout` (default: just print).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deliver: Option<String>,
}

impl CronJob {
    pub fn new(name: &str, prompt: &str, schedule: CronSchedule, cwd: &str) -> Result<Self> {
        let name = name.trim();
        if name.is_empty() {
            bail!("cron job name must not be empty");
        }
        let prompt = prompt.trim();
        if prompt.is_empty() {
            bail!("cron job prompt must not be empty");
        }
        schedule.validate()?;
        Ok(Self {
            id: new_id("job"),
            name: name.to_string(),
            prompt: prompt.to_string(),
            schedule,
            enabled: true,
            cwd: cwd.to_string(),
            created_at: now_rfc3339(),
            last_run: None,
            last_status: None,
            last_session: None,
            deliver: None,
        })
    }

    /// True when the job should run at `now`. A job with no previous run is due
    /// as soon as its window opens; daily jobs only fire once per day even if
    /// the scheduler was down when the window opened.
    pub fn is_due(&self, now: DateTime<Local>) -> bool {
        if !self.enabled {
            return false;
        }
        let last = self.last_run.as_deref().and_then(parse_timestamp);
        match &self.schedule {
            CronSchedule::Every { secs } => {
                let interval = (*secs).max(1) as i64;
                match last {
                    None => true,
                    Some(last) => now.signed_duration_since(last).num_seconds() >= interval,
                }
            }
            CronSchedule::Daily { at } => {
                let Ok(time) = parse_daily(at) else {
                    return false;
                };
                let target = local_today_at(&now, time);
                if now < target {
                    return false;
                }
                match last {
                    None => true,
                    Some(last) => last < target,
                }
            }
            CronSchedule::Cron { expr } => {
                let Ok(parsed) = CronExpr::parse(expr) else {
                    return false;
                };
                if !parsed.matches(&now) {
                    return false;
                }
                // Fire at most once per matching minute.
                use chrono::Timelike;
                let minute_start = now.with_second(0).and_then(|t| t.with_nanosecond(0));
                match (last, minute_start) {
                    (Some(last), Some(start)) => last < start,
                    _ => true,
                }
            }
        }
    }

    /// Best-effort next fire time, used by `cron list`.
    pub fn next_run(&self, now: DateTime<Local>) -> Option<DateTime<Local>> {
        match &self.schedule {
            CronSchedule::Every { secs } => {
                let interval = (*secs).max(1) as i64;
                match self.last_run.as_deref().and_then(parse_timestamp) {
                    Some(last) => Some(last + ChronoDuration::seconds(interval)),
                    None => Some(now),
                }
            }
            CronSchedule::Daily { at } => {
                let time = parse_daily(at).ok()?;
                let today = local_today_at(&now, time);
                Some(if now < today {
                    today
                } else {
                    today + ChronoDuration::days(1)
                })
            }
            CronSchedule::Cron { expr } => {
                let parsed = CronExpr::parse(expr).ok()?;
                parsed.next_after(now)
            }
        }
    }
}

fn parse_timestamp(raw: &str) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Local))
}

fn local_today_at(now: &DateTime<Local>, time: NaiveTime) -> DateTime<Local> {
    let naive = now.date_naive().and_time(time);
    Local.from_local_datetime(&naive).earliest().unwrap_or(*now)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CronFile {
    #[serde(default)]
    pub jobs: Vec<CronJob>,
}

/// JSON-backed job store. Every mutation rewrites the file atomically, so a
/// crashed daemon never leaves a half-written schedule behind.
pub struct CronStore {
    path: PathBuf,
}

impl CronStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<CronFile> {
        let Ok(raw) = std::fs::read_to_string(&self.path) else {
            return Ok(CronFile::default());
        };
        if raw.trim().is_empty() {
            return Ok(CronFile::default());
        }
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", self.path.display()))
    }

    pub fn save(&self, file: &CronFile) -> Result<()> {
        let text = serde_json::to_string_pretty(file).context("serializing cron jobs")?;
        atomic_write(&self.path, &text)
    }

    pub fn add(&self, job: CronJob) -> Result<CronJob> {
        let mut file = self.load()?;
        if file.jobs.iter().any(|existing| existing.name == job.name) {
            bail!("cron job '{}' already exists", job.name);
        }
        file.jobs.push(job.clone());
        self.save(&file)?;
        Ok(job)
    }

    pub fn remove(&self, key: &str) -> Result<CronJob> {
        let mut file = self.load()?;
        let index = find_index(&file, key)?;
        let job = file.jobs.remove(index);
        self.save(&file)?;
        Ok(job)
    }

    pub fn set_enabled(&self, key: &str, enabled: bool) -> Result<CronJob> {
        let mut file = self.load()?;
        let index = find_index(&file, key)?;
        file.jobs[index].enabled = enabled;
        let job = file.jobs[index].clone();
        self.save(&file)?;
        Ok(job)
    }

    pub fn mark_run(&self, id: &str, status: &str, session: Option<&str>) -> Result<()> {
        let mut file = self.load()?;
        if let Some(job) = file.jobs.iter_mut().find(|job| job.id == id) {
            job.last_run = Some(now_rfc3339());
            job.last_status = Some(status.to_string());
            if let Some(session) = session {
                job.last_session = Some(session.to_string());
            }
            self.save(&file)?;
        }
        Ok(())
    }
}

fn find_index(file: &CronFile, key: &str) -> Result<usize> {
    file.jobs
        .iter()
        .position(|job| job.id == key || job.name == key)
        .ok_or_else(|| anyhow!("cron job '{key}' not found"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use tempfile::TempDir;

    fn at(hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, 5, hour, minute, 0)
            .single()
            .unwrap()
    }

    fn job(schedule: CronSchedule) -> CronJob {
        CronJob::new("nightly", "run the tests", schedule, "/tmp").unwrap()
    }

    #[test]
    fn every_schedule_respects_the_interval() {
        let mut job = job(CronSchedule::Every { secs: 3_600 });
        assert!(job.is_due(at(10, 0)));
        job.last_run = Some(at(9, 0).to_rfc3339());
        assert!(job.is_due(at(10, 0)));
        job.last_run = Some(at(9, 30).to_rfc3339());
        assert!(!job.is_due(at(10, 0)));
        assert_eq!(job.next_run(at(10, 0)).unwrap(), at(10, 30));
    }

    #[test]
    fn daily_schedule_fires_once_per_day() {
        let mut job = job(CronSchedule::Daily { at: "02:30".into() });
        assert!(!job.is_due(at(2, 0)));
        assert!(job.is_due(at(2, 45)));
        job.last_run = Some(at(2, 45).to_rfc3339());
        assert!(!job.is_due(at(9, 0)));
        assert_eq!(
            job.next_run(at(9, 0)).unwrap(),
            at(2, 30) + ChronoDuration::days(1)
        );
    }

    #[test]
    fn paused_jobs_never_fire() {
        let mut job = job(CronSchedule::Every { secs: 60 });
        job.enabled = false;
        assert!(!job.is_due(at(12, 0)));
    }

    #[test]
    fn invalid_schedules_are_rejected() {
        assert!(CronSchedule::Daily { at: "25:99".into() }
            .validate()
            .is_err());
        assert!(CronSchedule::Every { secs: 0 }.validate().is_err());
        assert!(CronSchedule::Daily { at: "07:05".into() }
            .validate()
            .is_ok());
    }

    #[test]
    fn store_roundtrip_and_duplicate_names() {
        let tmp = TempDir::new().unwrap();
        let store = CronStore::new(tmp.path().join("cron.json"));
        let added = store
            .add(job(CronSchedule::Daily { at: "02:30".into() }))
            .unwrap();
        assert_eq!(store.load().unwrap().jobs.len(), 1);
        assert!(store.add(job(CronSchedule::Every { secs: 60 })).is_err());

        store.mark_run(&added.id, "ok", Some("ses_1")).unwrap();
        let saved = store.load().unwrap();
        assert_eq!(saved.jobs[0].last_status.as_deref(), Some("ok"));
        assert_eq!(saved.jobs[0].last_session.as_deref(), Some("ses_1"));
        assert!(saved.jobs[0].last_run.is_some());

        store.set_enabled("nightly", false).unwrap();
        assert!(!store.load().unwrap().jobs[0].enabled);
        assert_eq!(store.remove("nightly").unwrap().name, "nightly");
        assert!(store.load().unwrap().jobs.is_empty());
        assert!(store.remove("nightly").is_err());
    }

    #[test]
    fn job_lock_blocks_an_overlapping_run() {
        let tmp = TempDir::new().unwrap();
        let lock = JobLock::acquire(tmp.path(), "job-1").unwrap();
        assert!(JobLock::acquire(tmp.path(), "job-1").is_err());
        drop(lock);
        assert!(JobLock::acquire(tmp.path(), "job-1").is_ok());
    }

    #[test]
    fn job_lock_reclaims_a_stale_file() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("job-1.lock");
        std::fs::write(&path, format!("{}\n{}", "2020-01-01T00:00:00+00:00", 4242)).unwrap();
        let lock = JobLock::acquire(tmp.path(), "job-1").unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(!body.contains("2020-01-01"));
        drop(lock);
    }

    #[test]
    fn labels_are_human_readable() {
        assert_eq!(CronSchedule::Every { secs: 7_200 }.label(), "every 2h");
        assert_eq!(CronSchedule::Every { secs: 300 }.label(), "every 5m");
        assert_eq!(CronSchedule::Every { secs: 45 }.label(), "every 45s");
        assert_eq!(
            CronSchedule::Daily { at: "23:15".into() }.label(),
            "daily at 23:15"
        );
    }
    #[test]
    fn cron_expression_matches_weekday_mornings() {
        let parsed = CronExpr::parse("0 9 * * 1-5").unwrap();
        // 2026-12-07 is a Monday; 2026-12-05 is a Saturday.
        let monday = Local
            .with_ymd_and_hms(2026, 12, 7, 9, 0, 0)
            .single()
            .unwrap();
        let saturday = Local
            .with_ymd_and_hms(2026, 12, 5, 9, 0, 0)
            .single()
            .unwrap();
        assert!(parsed.matches(&monday));
        assert!(!parsed.matches(&saturday));
        let off_hour = Local
            .with_ymd_and_hms(2026, 12, 7, 10, 0, 0)
            .single()
            .unwrap();
        assert!(!parsed.matches(&off_hour));
        let next = parsed.next_after(saturday).unwrap();
        assert_eq!(next, monday);
    }

    #[test]
    fn cron_expression_step_and_lists() {
        let parsed = CronExpr::parse("*/15 9,17 * * *").unwrap();
        let t = Local
            .with_ymd_and_hms(2026, 12, 7, 17, 30, 0)
            .single()
            .unwrap();
        assert!(parsed.matches(&t));
        let t2 = Local
            .with_ymd_and_hms(2026, 12, 7, 17, 31, 0)
            .single()
            .unwrap();
        assert!(!parsed.matches(&t2));
    }

    #[test]
    fn cron_expression_rejects_garbage() {
        assert!(CronExpr::parse("0 9 * *").is_err());
        assert!(CronExpr::parse("99 9 * * *").is_err());
        assert!(CronExpr::parse("0 9 * * mon").is_err());
        assert!(CronExpr::parse("*/0 9 * * *").is_err());
    }

    #[test]
    fn cron_schedule_variant_is_due_once_per_minute() {
        let mut job = job(CronSchedule::Cron {
            expr: "0 9 * * *".into(),
        });
        let t = Local
            .with_ymd_and_hms(2026, 12, 7, 9, 0, 30)
            .single()
            .unwrap();
        assert!(job.is_due(t));
        job.last_run = Some(t.to_rfc3339());
        assert!(!job.is_due(t));
    }
}
