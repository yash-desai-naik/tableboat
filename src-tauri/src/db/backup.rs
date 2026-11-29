//! Scheduled local backups: the job list, running one (`tb backup run`), retention, and the OS
//! scheduler entry (Windows Task Scheduler / macOS launchd).
//!
//! Jobs live in `backups.json` in the data folder; what their runs produced (last result, the
//! files written) in `backup-state/<job id>.json`, one file per job, so saving a job in the app
//! never overwrites what a scheduled run just recorded, and two jobs finishing together don't
//! overwrite each other. Each run appends a line to `backup-runs.log`.
//!
//! The OS scheduler starts `tb backup run <id>` at the chosen times, so backups happen with the
//! app closed and the app itself never wakes up for them. Everything that builds a scheduler
//! entry is a pure function (tested here); only `os_sync` / `os_remove` run anything.

use super::export::{self, DumpOptions};
use super::{Backend, SessionHandle};
use crate::conn::model::{Connection, Engine, Secrets};
use crate::paths;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const JOBS_FILE: &str = "backups.json";
const STATE_DIR: &str = "backup-state";
const LOG_FILE: &str = "backup-runs.log";
/// The run log is trimmed to its newest half when it grows past this.
const LOG_MAX: u64 = 256 * 1024;
/// A lock older than this is from a run that died; it no longer blocks a new run.
const LOCK_STALE_SECS: u64 = 12 * 3600;
pub const DEFAULT_PATTERN: &str = "{database}_{timestamp}";

// ---------- the job ----------

/// When a job runs, in the computer's local time ("HH:MM").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase", tag = "kind")]
pub enum Schedule {
    /// Every day at `time`.
    Daily { time: String },
    /// Every `every` hours, starting at `start` (Windows; macOS counts from when it was loaded).
    Hourly { every: u32, start: String },
    /// On these days (0 = Sunday … 6 = Saturday) at `time`.
    Weekly { days: Vec<u8>, time: String },
}

impl Default for Schedule {
    fn default() -> Self {
        Schedule::Daily { time: "02:00".into() }
    }
}

const DAY_NAMES: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

impl Schedule {
    /// "daily at 02:00", "every 6 hours from 00:00", "Mon, Thu at 23:30".
    pub fn describe(&self) -> String {
        match self {
            Schedule::Daily { time } => format!("daily at {time}"),
            Schedule::Hourly { every, start } => {
                format!("every {every} hour{} from {start}", if *every == 1 { "" } else { "s" })
            }
            Schedule::Weekly { days, time } => {
                let names: Vec<&str> = days.iter().filter_map(|d| DAY_NAMES.get(*d as usize)).map(|n| &n[..3]).collect();
                format!("{} at {time}", names.join(", "))
            }
        }
    }

    fn validate(&self) -> Result<(), String> {
        match self {
            Schedule::Daily { time } => hh_mm(time).map(|_| ()),
            Schedule::Hourly { every, start } => {
                if !(1..=24).contains(every) {
                    return Err("Run it every 1 to 24 hours.".into());
                }
                hh_mm(start).map(|_| ())
            }
            Schedule::Weekly { days, time } => {
                if days.is_empty() {
                    return Err("Pick at least one day of the week.".into());
                }
                if days.iter().any(|d| *d > 6) {
                    return Err("Days of the week are 0 (Sunday) to 6 (Saturday).".into());
                }
                hh_mm(time).map(|_| ())
            }
        }
    }
}

/// "02:30" → (2, 30).
pub fn hh_mm(s: &str) -> Result<(u32, u32), String> {
    let bad = || format!("\"{s}\" isn't a time: use HH:MM, e.g. 02:30.");
    let (h, m) = s.trim().split_once(':').ok_or_else(bad)?;
    let h: u32 = h.parse().map_err(|_| bad())?;
    let m: u32 = m.parse().map_err(|_| bad())?;
    if h > 23 || m > 59 {
        return Err(bad());
    }
    Ok((h, m))
}

fn yes() -> bool {
    true
}
fn default_keep() -> u32 {
    7
}
fn default_pattern() -> String {
    DEFAULT_PATTERN.into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub connection_id: String,
    /// The databases (schemas) to back up; SQLite: `main`.
    #[serde(default)]
    pub databases: Vec<String>,
    /// Only these tables or collections; empty = all.
    #[serde(default)]
    pub tables: Vec<String>,
    /// Rows too, not only the structure.
    #[serde(default = "yes")]
    pub include_data: bool,
    #[serde(default)]
    pub schedule: Schedule,
    /// Where the files go; empty = the default folder (see `destination`).
    #[serde(default)]
    pub folder: String,
    /// File name without extension: {connection}, {database}, {date}, {time}, {timestamp}.
    #[serde(default = "default_pattern")]
    pub pattern: String,
    #[serde(default = "yes")]
    pub gzip: bool,
    /// Keep the newest N backups per database; 0 keeps all.
    #[serde(default = "default_keep")]
    pub keep: u32,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// The scheduler entry registered for this job (task name or launchd label); set by `os_sync`.
    #[serde(default)]
    pub os_entry: Option<String>,
}

/// A file (or MongoDB folder) a run wrote.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupFile {
    pub database: String,
    pub path: String,
    /// Unix seconds.
    pub at: u64,
    pub size: u64,
}

/// What a job's runs produced.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RunState {
    /// Unix seconds of the last run's end.
    pub last_run: Option<u64>,
    pub last_ok: Option<bool>,
    /// What was backed up, or the error.
    pub last_message: Option<String>,
    /// Bytes written by the last successful run.
    pub last_size: Option<u64>,
    /// Every backup this job wrote that retention hasn't removed yet, oldest first. Retention only
    /// ever deletes paths in this list.
    pub files: Vec<BackupFile>,
}

// ---------- storage ----------

fn read_json<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T, String> {
    match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(T::default()),
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{} is damaged: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(format!("Could not read {}: {e}", path.display())),
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    paths::write_atomic(path, &text).map_err(|e| format!("Could not write {}: {e}", path.display()))
}

#[derive(Default, Serialize, Deserialize)]
struct JobsFile {
    #[serde(default)]
    jobs: Vec<Job>,
}

/// The saved jobs, in the order they were added.
pub fn load_jobs(dir: &Path) -> Result<Vec<Job>, String> {
    Ok(read_json::<JobsFile>(&dir.join(JOBS_FILE))?.jobs)
}

fn save_jobs(dir: &Path, jobs: &[Job]) -> Result<(), String> {
    write_json(&dir.join(JOBS_FILE), &JobsFile { jobs: jobs.to_vec() })
}

fn state_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(STATE_DIR).join(format!("{}.json", safe_name(id)))
}

/// Every job's run state, by job id.
pub fn load_state(dir: &Path) -> Result<BTreeMap<String, RunState>, String> {
    let mut out = BTreeMap::new();
    let Ok(rd) = std::fs::read_dir(dir.join(STATE_DIR)) else { return Ok(out) };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.extension().is_some_and(|e| e == "json") {
            if let (Some(id), Ok(state)) = (p.file_stem().map(|s| s.to_string_lossy().into_owned()), read_json::<RunState>(&p)) {
                out.insert(id, state);
            }
        }
    }
    Ok(out)
}

/// Re-read one job's state file, change it and write it back.
fn update_state(dir: &Path, id: &str, f: impl FnOnce(&mut RunState)) -> Result<RunState, String> {
    let path = state_path(dir, id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let mut state: RunState = read_json(&path)?;
    f(&mut state);
    write_json(&path, &state)?;
    Ok(state)
}

/// Record a run that failed before it could start (the job's connection deleted, the keychain
/// unreadable…), so a scheduled run with no console still shows its error in the app and the log.
pub fn record_failure(dir: &Path, job: &Job, message: &str) {
    let now = paths::now_secs();
    let _ = update_state(dir, &job.id, |s| {
        s.last_run = Some(now);
        s.last_ok = Some(false);
        s.last_message = Some(message.to_string());
    });
    log(dir, &format!("{}  FAILED  {}", job.name, message.replace('\n', " | ")));
}

pub fn log_path(dir: &Path) -> PathBuf {
    dir.join(LOG_FILE)
}

/// Append a line to the run log, trimming it to its newest half when it gets big.
fn log(dir: &Path, line: &str) {
    let path = log_path(dir);
    if std::fs::metadata(&path).map(|m| m.len() > LOG_MAX).unwrap_or(false) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            // Start after a line break (a byte search: never inside a multi-byte character).
            let cut = text.len() - (LOG_MAX as usize / 2).min(text.len());
            let start = text.as_bytes()[cut..].iter().position(|&b| b == b'\n').map(|i| cut + i + 1).unwrap_or(text.len());
            let _ = paths::write_atomic(&path, &text[start..]);
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{}  {line}", paths::utc_stamp(paths::now_secs()));
    }
}

/// The newest `lines` lines of the run log.
pub fn log_tail(dir: &Path, lines: usize) -> String {
    let text = std::fs::read_to_string(log_path(dir)).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

/// A job by id, exact name (any case), or a unique part of its name.
pub fn find<'a>(jobs: &'a [Job], query: &str) -> Result<&'a Job, String> {
    let q = query.trim().to_lowercase();
    if let Some(j) = jobs.iter().find(|j| j.id == query.trim() || j.name.to_lowercase() == q) {
        return Ok(j);
    }
    let hits: Vec<&Job> = jobs.iter().filter(|j| j.name.to_lowercase().contains(&q)).collect();
    match hits.as_slice() {
        [one] => Ok(one),
        [] if jobs.is_empty() => Err("There are no backup jobs yet. Add one in the app: Scheduled Backups… in the command palette.".into()),
        [] => Err(format!("No backup job matches \"{query}\". See `tb backup list`.")),
        _ => Err(format!(
            "\"{query}\" matches several jobs: {}.",
            hits.iter().map(|j| format!("\"{}\"", j.name)).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// Why a connection can't be backed up on a schedule, if it can't.
pub fn unschedulable(conn: &Connection) -> Option<String> {
    if conn.engine == Engine::Postgres {
        return Some(format!("{} connections can't be backed up yet.", conn.engine.label()));
    }
    if !conn.save_password && conn.engine != Engine::Sqlite {
        return Some(format!(
            "\"{}\" asks for its password every time, so a backup can't run on its own. Edit the connection and save its password first.",
            conn.display_name()
        ));
    }
    None
}

fn name_chars_ok(s: &str) -> bool {
    !s.chars().any(|c| "\\/:*?\"<>|".contains(c) || c.is_control())
}

/// Check a job before saving it. `others` are the other saved jobs (names must be unique).
pub fn validate(job: &Job, conn: &Connection, others: &[Job]) -> Result<(), String> {
    let name = job.name.trim();
    if name.is_empty() {
        return Err("Give the backup a name.".into());
    }
    if name.chars().count() > 80 {
        return Err("Keep the name under 80 characters.".into());
    }
    if !name_chars_ok(name) {
        return Err("A backup name can't contain \\ / : * ? \" < > |.".into());
    }
    if others.iter().any(|o| o.id != job.id && o.name.trim().eq_ignore_ascii_case(name)) {
        return Err(format!("There's already a backup called \"{name}\"."));
    }
    if let Some(why) = unschedulable(conn) {
        return Err(why);
    }
    if job.databases.iter().all(|d| d.trim().is_empty()) {
        return Err("Pick at least one database.".into());
    }
    if job.databases.len() > 1 && !job.tables.is_empty() {
        return Err("Pick tables only when backing up a single database.".into());
    }
    job.schedule.validate()?;
    let p = job.pattern.trim();
    if !(p.contains("{timestamp}") || (p.contains("{date}") && p.contains("{time}"))) {
        return Err("The file name needs {timestamp} (or {date} and {time}) so backups don't overwrite each other.".into());
    }
    if job.databases.len() > 1 && !job.folder.trim().is_empty() && !p.contains("{database}") {
        return Err("With several databases in one folder, put {database} in the file name.".into());
    }
    if !name_chars_ok(p) {
        return Err("The file name pattern can't contain \\ / : * ? \" < > |.".into());
    }
    Ok(())
}

/// Validate and save a new or edited job (a new one gets an id). The scheduler entry is kept
/// as stored; call `os_sync` afterwards.
pub fn upsert(dir: &Path, mut job: Job, conn: &Connection) -> Result<(Option<Job>, Job), String> {
    let mut jobs = load_jobs(dir)?;
    job.name = job.name.trim().to_string();
    job.pattern = job.pattern.trim().to_string();
    job.folder = job.folder.trim().to_string();
    job.databases = job.databases.iter().map(|d| d.trim().to_string()).filter(|d| !d.is_empty()).collect();
    job.databases.dedup();
    job.tables.retain(|t| !t.trim().is_empty());
    if let Schedule::Weekly { days, .. } = &mut job.schedule {
        days.sort_unstable();
        days.dedup();
    }
    validate(&job, conn, &jobs)?;
    let old = jobs.iter().position(|j| j.id == job.id && !job.id.is_empty());
    let previous = match old {
        Some(i) => {
            // The scheduler entry is only ever changed by os_sync, never by the dialog.
            job.os_entry = jobs[i].os_entry.clone();
            Some(std::mem::replace(&mut jobs[i], job.clone()))
        }
        None => {
            job.id = uuid::Uuid::new_v4().to_string();
            job.os_entry = None;
            jobs.push(job.clone());
            None
        }
    };
    save_jobs(dir, &jobs)?;
    Ok((previous, job))
}

/// Record the scheduler entry a job now has.
pub fn set_os_entry(dir: &Path, id: &str, entry: Option<String>) -> Result<(), String> {
    let mut jobs = load_jobs(dir)?;
    if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
        j.os_entry = entry;
        save_jobs(dir, &jobs)?;
    }
    Ok(())
}

/// Forget a job and its run history. Its backup files stay where they are.
pub fn remove(dir: &Path, id: &str) -> Result<Job, String> {
    let mut jobs = load_jobs(dir)?;
    let i = jobs.iter().position(|j| j.id == id).ok_or("That backup job no longer exists.")?;
    let job = jobs.remove(i);
    save_jobs(dir, &jobs)?;
    let _ = std::fs::remove_file(state_path(dir, id));
    Ok(job)
}

// ---------- names and folders ----------

/// Replace characters Windows doesn't allow in file names.
fn safe_name(s: &str) -> String {
    let out: String = s.trim().chars().map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '_' } else { c }).collect();
    let out = out.trim_matches(['.', ' ']).to_string();
    if out.is_empty() { "_".into() } else { out }
}

/// Where default backup folders start: `~/.tableboat/backups`, or `<data dir>/backups` when
/// TABLEBOAT_DATA_DIR is set (tests and portable copies stay inside their own folder).
pub fn default_base(data_dir: &Path) -> PathBuf {
    let custom = std::env::var_os("TABLEBOAT_DATA_DIR").is_some_and(|v| !v.is_empty());
    match paths::home_dir() {
        Some(home) if !custom => home.join(".tableboat").join("backups"),
        _ => data_dir.join("backups"),
    }
}

/// The folder a job writes one database's backups to: its own folder, else
/// `<base>/<connection>/<database>`.
pub fn destination(job: &Job, conn: &Connection, database: &str, base: &Path) -> PathBuf {
    if job.folder.is_empty() {
        base.join(safe_name(&conn.display_name())).join(safe_name(database))
    } else {
        paths::expand_home(&job.folder)
    }
}

/// "2026-11-29_093015Z" (UTC: no time zone library in the build).
pub fn file_stamp(secs: u64) -> (String, String) {
    let date = paths::utc_stamp(secs)[..10].to_string();
    let t = secs % 86_400;
    (date, format!("{:02}{:02}{:02}Z", t / 3600, (t % 3600) / 60, t % 60))
}

/// The file name (without extension) for one database's backup.
pub fn file_stem(pattern: &str, conn: &Connection, database: &str, secs: u64) -> String {
    let (date, time) = file_stamp(secs);
    let name = pattern
        .replace("{timestamp}", &format!("{date}_{time}"))
        .replace("{date}", &date)
        .replace("{time}", &time)
        .replace("{connection}", &conn.display_name())
        .replace("{database}", database);
    safe_name(&name)
}

// ---------- running a job ----------

/// What a run did.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunOutcome {
    pub ok: bool,
    /// One line per database, or the error.
    pub message: String,
    pub files: Vec<BackupFile>,
    pub size: u64,
    /// Old backups removed by "keep last N".
    pub removed: usize,
}

/// Held while a job runs; a second run of the same job (the schedule and "Run now" together)
/// is refused instead of writing the same files twice.
struct Lock(PathBuf);

impl Lock {
    fn take(dir: &Path, id: &str) -> Result<Self, String> {
        let path = dir.join(format!("backup-{}.lock", safe_name(id)));
        let stale = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age.as_secs() > LOCK_STALE_SECS);
        if stale {
            let _ = std::fs::remove_file(&path);
        }
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                let _ = write!(f, "{}", std::process::id());
                Ok(Lock(path))
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err("This backup is already running.".into()),
            Err(e) => Err(format!("Could not write {}: {e}", path.display())),
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn size_of(path: &Path) -> u64 {
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => std::fs::read_dir(path)
            .map(|rd| rd.flatten().map(|e| size_of(&e.path())).sum())
            .unwrap_or(0),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

/// Compress `from` into `to` (streamed; memory stays small).
fn gzip_file(from: &Path, to: &Path) -> Result<(), String> {
    let mut input = std::io::BufReader::new(std::fs::File::open(from).map_err(|e| format!("Could not read {}: {e}", from.display()))?);
    let out = std::fs::File::create(to).map_err(|e| format!("Could not write {}: {e}", to.display()))?;
    let mut enc = flate2::write::GzEncoder::new(std::io::BufWriter::new(out), flate2::Compression::default());
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = input.read(&mut buf).map_err(|e| format!("Could not read {}: {e}", from.display()))?;
        if n == 0 {
            break;
        }
        enc.write_all(&buf[..n]).map_err(|e| format!("Could not write {}: {e}", to.display()))?;
    }
    let mut w = enc.finish().map_err(|e| format!("Could not write {}: {e}", to.display()))?;
    w.flush().map_err(|e| format!("Could not write {}: {e}", to.display()))
}

/// Compress each `.json` file in `folder` to `.json.gz` and remove the original. The list is
/// read first, so the new files are never picked up again.
fn gzip_folder(folder: &Path) -> Result<(), String> {
    let files: Vec<PathBuf> = std::fs::read_dir(folder)
        .map_err(|e| format!("Could not read {}: {e}", folder.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "json"))
        .collect();
    for p in files {
        let mut gz = p.clone().into_os_string();
        gz.push(".gz");
        gzip_file(&p, Path::new(&gz))?;
        std::fs::remove_file(&p).map_err(|e| format!("Could not remove {}: {e}", p.display()))?;
    }
    Ok(())
}

/// A name in `folder` not taken yet: `stem.ext`, else `stem-2.ext`, …
fn free_path(folder: &Path, stem: &str, ext: &str) -> PathBuf {
    let name = |n: u32| if n == 1 { format!("{stem}{ext}") } else { format!("{stem}-{n}{ext}") };
    let mut n = 1;
    while folder.join(name(n)).exists() {
        n += 1;
    }
    folder.join(name(n))
}

/// Dump one database into `folder`: written under a temporary name first, compressed if asked,
/// then renamed into place, so a half-written backup never looks like a finished one.
async fn backup_database(
    session: &SessionHandle,
    runs: &super::query::Runs,
    job: &Job,
    database: &str,
    folder: &Path,
    secs: u64,
) -> Result<(PathBuf, String), String> {
    std::fs::create_dir_all(folder).map_err(|e| format!("Could not create {}: {e}", folder.display()))?;
    let mongo = matches!(session.backend, Backend::Mongo(_));
    let stem = file_stem(&job.pattern, &session.connection, database, secs);
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let opts = DumpOptions { tables: Some(job.tables.clone()).filter(|t| !t.is_empty()), data: job.include_data };

    if mongo {
        let tmp = folder.join(format!(".{stem}.{tag}.partial"));
        let result = async {
            let stats = export::dump(session, runs, database, &tmp, &opts).await?;
            if job.gzip {
                gzip_folder(&tmp)?;
            }
            let target = free_path(folder, &stem, "");
            std::fs::rename(&tmp, &target).map_err(|e| format!("Could not move the backup into {}: {e}", target.display()))?;
            Ok::<_, String>((target, stats.describe()))
        }
        .await;
        if result.is_err() {
            // Only our own, freshly made temporary folder.
            let _ = std::fs::remove_dir_all(&tmp);
        }
        return result;
    }

    let plain = folder.join(format!(".{stem}.{tag}.partial.sql"));
    let packed = folder.join(format!(".{stem}.{tag}.partial.sql.gz"));
    let result = async {
        let stats = export::dump(session, runs, database, &plain, &opts).await?;
        let (from, ext) = if job.gzip {
            gzip_file(&plain, &packed)?;
            let _ = std::fs::remove_file(&plain);
            (&packed, ".sql.gz")
        } else {
            (&plain, ".sql")
        };
        let target = free_path(folder, &stem, ext);
        std::fs::rename(from, &target).map_err(|e| format!("Could not move the backup into {}: {e}", target.display()))?;
        Ok::<_, String>((target, stats.describe()))
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(&plain);
        let _ = std::fs::remove_file(&packed);
    }
    result
}

/// "keep last N": per database, delete this job's own older backups (only paths it recorded
/// writing). Paths that are already gone are forgotten. Returns how many were removed.
fn apply_retention(state: &mut RunState, keep: u32) -> usize {
    state.files.retain(|f| Path::new(&f.path).exists());
    if keep == 0 {
        return 0;
    }
    let mut removed = 0;
    let databases: Vec<String> = state.files.iter().map(|f| f.database.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    for db in databases {
        let mut mine: Vec<usize> = (0..state.files.len()).filter(|&i| state.files[i].database == db).collect();
        mine.sort_by_key(|&i| state.files[i].at);
        let extra = mine.len().saturating_sub(keep as usize);
        let mut drop_paths = vec![];
        for &i in &mine[..extra] {
            let p = PathBuf::from(&state.files[i].path);
            let gone = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
            if gone.is_ok() {
                removed += 1;
                drop_paths.push(state.files[i].path.clone());
            }
        }
        state.files.retain(|f| !drop_paths.contains(&f.path));
    }
    removed
}

/// Everything a run needs from outside, so tests can pass a scratch folder and no keychain.
pub struct RunContext<'a> {
    /// Where jobs, state, lock and log live.
    pub data_dir: &'a Path,
    /// Where default backup folders start (`default_base`).
    pub base: &'a Path,
    pub known_hosts: PathBuf,
}

/// Run a job now: connect (read only, nothing is changed on the server), dump each database,
/// apply "keep last N", record the result and log it. `progress` gets a line per step.
/// Errors are recorded too, so a scheduled run that fails shows up in the app.
pub async fn run(ctx: &RunContext<'_>, job: &Job, conn: &Connection, secrets: &Secrets, progress: &(dyn Fn(String) + Send + Sync)) -> RunOutcome {
    let outcome = match Lock::take(ctx.data_dir, &job.id) {
        Ok(_lock) => run_locked(ctx, job, conn, secrets, progress).await,
        Err(e) => RunOutcome { ok: false, message: e, files: vec![], size: 0, removed: 0 },
    };
    let now = paths::now_secs();
    let recorded = update_state(ctx.data_dir, &job.id, |s| {
        s.last_run = Some(now);
        s.last_ok = Some(outcome.ok);
        s.last_message = Some(outcome.message.clone());
        if outcome.ok {
            s.last_size = Some(outcome.size);
        }
        s.files.extend(outcome.files.iter().cloned());
    });
    let mut outcome = outcome;
    if outcome.ok {
        // Only after a good run, so a failing job never eats its older backups.
        let mut removed = 0;
        let _ = update_state(ctx.data_dir, &job.id, |s| removed = apply_retention(s, job.keep));
        outcome.removed = removed;
    }
    if let Err(e) = recorded {
        outcome.message.push_str(&format!(" (Could not record the result: {e})"));
    }
    let status = if outcome.ok { "ok" } else { "FAILED" };
    log(ctx.data_dir, &format!("{}  {status}  {}", job.name, outcome.message.replace('\n', " | ")));
    outcome
}

async fn run_locked(ctx: &RunContext<'_>, job: &Job, conn: &Connection, secrets: &Secrets, progress: &(dyn Fn(String) + Send + Sync)) -> RunOutcome {
    let fail = |message: String| RunOutcome { ok: false, message, files: vec![], size: 0, removed: 0 };
    if let Some(why) = unschedulable(conn) {
        return fail(why);
    }
    progress(format!("Connecting to {}…", conn.display_name()));
    let (backend, info, tunnel) = match super::open(conn, secrets, ctx.known_hosts.clone()).await {
        Ok(v) => v,
        Err(e) => return fail(format!("{}: {e}", conn.display_name())),
    };
    let session = SessionHandle {
        connection: conn.clone(),
        info,
        backend: backend.clone(),
        meta: Arc::new(tokio::sync::Mutex::new(super::meta::MetaCache::default())),
    };
    let runs = super::query::Runs::default();
    let mut files = vec![];
    let mut lines = vec![];
    let mut ok = true;
    let total = job.databases.len();
    for (i, database) in job.databases.iter().enumerate() {
        progress(format!("Backing up {database} ({}/{total})…", i + 1));
        let folder = destination(job, conn, database, ctx.base);
        let secs = paths::now_secs();
        match backup_database(&session, &runs, job, database, &folder, secs).await {
            Ok((path, what)) => {
                let size = size_of(&path);
                lines.push(format!("{database}: {what}, {} → {}", human_size(size), path.display()));
                files.push(BackupFile { database: database.clone(), path: path.display().to_string(), at: secs, size });
            }
            Err(e) => {
                ok = false;
                lines.push(format!("{database}: {e}"));
            }
        }
    }
    backend.close().await;
    drop(tunnel);
    let size = files.iter().map(|f| f.size).sum();
    RunOutcome { ok, message: lines.join("\n"), files, size, removed: 0 }
}

/// "1.4 MB".
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

// ---------- the OS scheduler ----------

/// Which scheduler this build uses: "windows", "macos" or "none".
pub fn scheduler_kind() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "none"
    }
}

/// The `tb` program next to the running one (the app and `tb` are installed side by side; in
/// development both are in target/debug).
pub fn tb_path() -> Result<PathBuf, String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let name = if cfg!(windows) { "tb.exe" } else { "tb" };
    if me.file_name().is_some_and(|n| n.eq_ignore_ascii_case(name)) {
        return Ok(me);
    }
    let tb = me.with_file_name(name);
    if tb.is_file() {
        Ok(tb)
    } else {
        Err(format!("{} wasn't found next to the app (development: run `cargo build --bin tb`).", tb.display()))
    }
}

/// The Task Scheduler task for a job: `\Tableboat\Tableboat backup – <name>`.
pub fn task_name(job_name: &str) -> String {
    let clean: String = job_name.trim().chars().map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { '_' } else { c }).collect();
    format!("\\Tableboat\\Tableboat backup \u{2013} {clean}")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// What the task starts: `conhost.exe --headless "<tb>" backup run <id>`, so no console window
/// opens over the user's work (tb is a console program).
pub fn windows_launcher(tb: &Path, job_id: &str) -> (String, String) {
    ("conhost.exe".into(), format!("--headless \"{}\" backup run {job_id}", tb.display()))
}

/// A Task Scheduler task definition (XML) for a job: runs as the signed-in user, only while
/// they are signed in (so it can read saved passwords), no admin rights, catches up a run
/// missed while the PC was off, never two at once, also on battery.
pub fn task_xml(job: &Job, tb: &Path, user: Option<&str>) -> String {
    const DAY_TAGS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    let at = |t: &str| {
        let (h, m) = hh_mm(t).unwrap_or((2, 0));
        format!("2025-01-01T{h:02}:{m:02}:00")
    };
    let trigger = match &job.schedule {
        Schedule::Daily { time } => format!(
            "    <CalendarTrigger>\n      <StartBoundary>{}</StartBoundary>\n      <Enabled>true</Enabled>\n      <ScheduleByDay>\n        <DaysInterval>1</DaysInterval>\n      </ScheduleByDay>\n    </CalendarTrigger>\n",
            at(time)
        ),
        Schedule::Weekly { days, time } => {
            let tags: String = days.iter().filter_map(|d| DAY_TAGS.get(*d as usize)).map(|d| format!("<{d} />")).collect();
            format!(
                "    <CalendarTrigger>\n      <StartBoundary>{}</StartBoundary>\n      <Enabled>true</Enabled>\n      <ScheduleByWeek>\n        <DaysOfWeek>{tags}</DaysOfWeek>\n        <WeeksInterval>1</WeeksInterval>\n      </ScheduleByWeek>\n    </CalendarTrigger>\n",
                at(time)
            )
        }
        Schedule::Hourly { every, start } => format!(
            "    <TimeTrigger>\n      <Repetition>\n        <Interval>PT{every}H</Interval>\n        <StopAtDurationEnd>false</StopAtDurationEnd>\n      </Repetition>\n      <StartBoundary>{}</StartBoundary>\n      <Enabled>true</Enabled>\n    </TimeTrigger>\n",
            at(start)
        ),
    };
    let user = user.map(|u| format!("      <UserId>{}</UserId>\n", xml_escape(u))).unwrap_or_default();
    let (command, args) = windows_launcher(tb, &job.id);
    let workdir = tb.parent().map(|p| p.display().to_string()).unwrap_or_default();
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Author>Tableboat</Author>
    <Description>{desc}</Description>
    <URI>{uri}</URI>
  </RegistrationInfo>
  <Triggers>
{trigger}  </Triggers>
  <Principals>
    <Principal id="Author">
{user}      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <ExecutionTimeLimit>PT12H</ExecutionTimeLimit>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>{args}</Arguments>
      <WorkingDirectory>{workdir}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#,
        desc = xml_escape(&format!("Tableboat backup \"{}\" ({}). Made by Tableboat; change it in the app.", job.name, job.schedule.describe())),
        uri = xml_escape(&task_name(&job.name)),
        command = xml_escape(&command),
        args = xml_escape(&args),
        workdir = xml_escape(&workdir),
    )
}

/// `schtasks.exe` arguments that create (or replace) the task from an XML file.
pub fn schtasks_create_args(task: &str, xml_file: &Path) -> Vec<String> {
    vec!["/Create".into(), "/TN".into(), task.into(), "/XML".into(), xml_file.display().to_string(), "/F".into()]
}

/// `schtasks.exe` arguments that delete the task.
pub fn schtasks_delete_args(task: &str) -> Vec<String> {
    vec!["/Delete".into(), "/TN".into(), task.into(), "/F".into()]
}

/// The launchd label for a job.
pub fn launchd_label(job_id: &str) -> String {
    format!("app.tableboat.backup.{job_id}")
}

/// A LaunchAgent property list for a job (macOS): `tb backup run <id>` at the chosen times.
/// launchd runs a calendar job missed during sleep when the Mac wakes.
pub fn launchd_plist(job: &Job, tb: &Path) -> String {
    let at = |t: &str, weekday: Option<u8>| {
        let (h, m) = hh_mm(t).unwrap_or((2, 0));
        let wd = weekday.map(|d| format!("<key>Weekday</key><integer>{d}</integer>")).unwrap_or_default();
        format!("    <dict>{wd}<key>Hour</key><integer>{h}</integer><key>Minute</key><integer>{m}</integer></dict>\n")
    };
    let when = match &job.schedule {
        Schedule::Daily { time } => format!("  <key>StartCalendarInterval</key>\n  <array>\n{}  </array>\n", at(time, None)),
        Schedule::Weekly { days, time } => {
            let items: String = days.iter().map(|d| at(time, Some(*d))).collect();
            format!("  <key>StartCalendarInterval</key>\n  <array>\n{items}  </array>\n")
        }
        Schedule::Hourly { every, .. } => format!("  <key>StartInterval</key>\n  <integer>{}</integer>\n", u64::from(*every) * 3600),
    };
    let arg = |s: &str| format!("    <string>{}</string>\n", xml_escape(s));
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  <string>{label}</string>\n  <key>ProgramArguments</key>\n  <array>\n{a1}{a2}{a3}{a4}  </array>\n{when}  <key>ProcessType</key>\n  <string>Background</string>\n  <key>LowPriorityIO</key>\n  <true/>\n</dict>\n</plist>\n",
        label = xml_escape(&launchd_label(&job.id)),
        a1 = arg(&tb.display().to_string()),
        a2 = arg("backup"),
        a3 = arg("run"),
        a4 = arg(&job.id),
    )
}

/// `launchctl` arguments: load an agent for the user, and unload it.
pub fn launchctl_bootstrap_args(uid: &str, plist: &Path) -> Vec<String> {
    vec!["bootstrap".into(), format!("gui/{uid}"), plist.display().to_string()]
}
pub fn launchctl_bootout_args(uid: &str, label: &str) -> Vec<String> {
    vec!["bootout".into(), format!("gui/{uid}/{label}")]
}

/// Why scheduler entries aren't touched in this process, if they aren't: a custom data folder
/// (the task wouldn't know about it) or TABLEBOAT_NO_SCHEDULER.
fn scheduler_off() -> Option<String> {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    if set("TABLEBOAT_NO_SCHEDULER") {
        return Some("Not scheduled: TABLEBOAT_NO_SCHEDULER is set. Run it with `tb backup run`.".into());
    }
    if set("TABLEBOAT_DATA_DIR") {
        return Some("Not scheduled: Tableboat is using a custom data folder (TABLEBOAT_DATA_DIR), which a scheduled run wouldn't see. Run it with `tb backup run`.".into());
    }
    if scheduler_kind() == "none" {
        return Some("Not scheduled: scheduled backups need Windows or macOS. Run it with `tb backup run` (e.g. from cron).".into());
    }
    None
}

#[cfg(windows)]
fn quiet(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW: no console flashes up from the app.
    cmd.creation_flags(0x0800_0000)
}

#[cfg(windows)]
fn schtasks(args: &[String]) -> Result<(), String> {
    let out = quiet(&mut std::process::Command::new("schtasks.exe"))
        .args(args)
        .output()
        .map_err(|e| format!("Could not run schtasks.exe: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(if text.is_empty() { String::from_utf8_lossy(&out.stdout).trim().to_string() } else { text })
}

#[cfg(windows)]
fn os_register(data_dir: &Path, job: &Job) -> Result<String, String> {
    let tb = tb_path()?;
    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) if !d.is_empty() && !u.is_empty() => Some(format!("{d}\\{u}")),
        (_, Ok(u)) if !u.is_empty() => Some(u),
        _ => None,
    };
    let xml = task_xml(job, &tb, user.as_deref());
    // schtasks reads the XML as UTF-16 (with a byte order mark).
    let mut bytes = vec![0xFF, 0xFE];
    for u in xml.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    let file = data_dir.join(format!("backup-task-{}.xml", &job.id));
    std::fs::write(&file, bytes).map_err(|e| format!("Could not write {}: {e}", file.display()))?;
    let name = task_name(&job.name);
    let result = schtasks(&schtasks_create_args(&name, &file));
    let _ = std::fs::remove_file(&file);
    result.map(|_| name).map_err(|e| format!("Task Scheduler refused the task: {e}"))
}

#[cfg(windows)]
fn os_unregister(entry: &str) -> Result<(), String> {
    match schtasks(&schtasks_delete_args(entry)) {
        Ok(()) => Ok(()),
        // Already gone (deleted by hand): nothing to do.
        Err(e) if e.to_lowercase().contains("cannot find") || e.to_lowercase().contains("does not exist") => Ok(()),
        Err(e) => Err(format!("Could not remove the scheduled task \"{entry}\": {e}")),
    }
}

#[cfg(target_os = "macos")]
fn uid() -> Result<String, String> {
    let out = std::process::Command::new("id").arg("-u").output().map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(target_os = "macos")]
fn agent_plist_path(label: &str) -> Result<PathBuf, String> {
    Ok(paths::home_dir().ok_or("No home folder.")?.join("Library/LaunchAgents").join(format!("{label}.plist")))
}

#[cfg(target_os = "macos")]
fn os_register(_data_dir: &Path, job: &Job) -> Result<String, String> {
    let tb = tb_path()?;
    let label = launchd_label(&job.id);
    let path = agent_plist_path(&label)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let uid = uid()?;
    let _ = std::process::Command::new("launchctl").args(launchctl_bootout_args(&uid, &label)).output();
    std::fs::write(&path, launchd_plist(job, &tb)).map_err(|e| format!("Could not write {}: {e}", path.display()))?;
    let out = std::process::Command::new("launchctl")
        .args(launchctl_bootstrap_args(&uid, &path))
        .output()
        .map_err(|e| format!("Could not run launchctl: {e}"))?;
    if !out.status.success() {
        return Err(format!("launchctl refused the job: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(label)
}

#[cfg(target_os = "macos")]
fn os_unregister(entry: &str) -> Result<(), String> {
    let uid = uid()?;
    let _ = std::process::Command::new("launchctl").args(launchctl_bootout_args(&uid, entry)).output();
    let path = agent_plist_path(entry)?;
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("Could not remove {}: {e}", path.display())),
        _ => Ok(()),
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn os_register(_data_dir: &Path, _job: &Job) -> Result<String, String> {
    Err("Scheduled backups need Windows or macOS.".into())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn os_unregister(_entry: &str) -> Result<(), String> {
    Ok(())
}

/// Bring a saved job's scheduler entry in line with it: remove the old entry (renamed or
/// disabled job), then register the job if it's enabled. Never fails the save: returns a note
/// for the user when the entry couldn't be made.
pub fn os_sync(data_dir: &Path, previous: Option<&Job>, job: &Job) -> Option<String> {
    if let Some(off) = scheduler_off() {
        return Some(off);
    }
    let old = previous.and_then(|p| p.os_entry.clone()).or_else(|| job.os_entry.clone());
    let mut notes = vec![];
    if let Some(old) = &old {
        // A task's name follows the job's name: re-create it rather than leave the old one.
        if let Err(e) = os_unregister(old) {
            notes.push(e);
        }
    }
    let entry = if job.enabled {
        match os_register(data_dir, job) {
            Ok(e) => Some(e),
            Err(e) => {
                notes.push(format!("Saved, but not scheduled: {e}"));
                None
            }
        }
    } else {
        None
    };
    if let Err(e) = set_os_entry(data_dir, &job.id, entry) {
        notes.push(e);
    }
    (!notes.is_empty()).then(|| notes.join("\n"))
}

/// Remove a deleted job's scheduler entry.
pub fn os_remove(job: &Job) -> Option<String> {
    let entry = job.os_entry.as_deref()?;
    if scheduler_off().is_some() {
        return None;
    }
    os_unregister(entry).err()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch folder under the system temp folder (point TMP/TEMP at a scratch folder when
    /// running these).
    fn scratch() -> PathBuf {
        let d = std::env::temp_dir().join(format!("tableboat-backup-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn sqlite_conn(dir: &Path) -> Connection {
        let file = dir.join("source.sqlite");
        let db = rusqlite::Connection::open(&file).unwrap();
        db.execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             INSERT INTO users (name) VALUES ('Asha'), ('Ben'), ('O''Neil');
             CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);
             INSERT INTO notes (body) VALUES ('hello');
             CREATE INDEX users_name ON users(name);",
        )
        .unwrap();
        drop(db);
        Connection {
            id: "c1".into(),
            name: "Local test".into(),
            engine: Engine::Sqlite,
            file: Some(file.display().to_string()),
            ..Connection::default()
        }
    }

    fn job(folder: &Path, gzip: bool, keep: u32) -> Job {
        Job {
            id: String::new(),
            name: "Nightly".into(),
            connection_id: "c1".into(),
            databases: vec!["main".into()],
            tables: vec![],
            include_data: true,
            schedule: Schedule::Daily { time: "02:30".into() },
            folder: folder.display().to_string(),
            pattern: DEFAULT_PATTERN.into(),
            gzip,
            keep,
            enabled: true,
            os_entry: None,
        }
    }

    fn quiet_progress(_: String) {}

    #[test]
    fn defaults_when_fields_are_missing() {
        let j: Job = serde_json::from_str(r#"{"name":"x","connectionId":"c"}"#).unwrap();
        assert!(j.include_data && j.enabled && j.gzip);
        assert_eq!(j.keep, 7);
        assert_eq!(j.pattern, DEFAULT_PATTERN);
        assert_eq!(j.schedule, Schedule::Daily { time: "02:00".into() });
        let s: Schedule = serde_json::from_str(r#"{"kind":"weekly","days":[1,4],"time":"23:30"}"#).unwrap();
        assert_eq!(s.describe(), "Mon, Thu at 23:30");
    }

    #[test]
    fn validation() {
        let dir = scratch();
        let conn = Connection { engine: Engine::Mysql, save_password: false, ..Connection::default() };
        let j = job(&dir, true, 3);
        assert!(validate(&j, &conn, &[]).unwrap_err().contains("asks for its password"));
        let conn = Connection { engine: Engine::Mysql, ..Connection::default() };
        assert!(validate(&j, &conn, &[]).is_ok());
        let other = Job { id: "other".into(), name: "NIGHTLY".into(), ..j.clone() };
        assert!(validate(&j, &conn, &[other]).unwrap_err().contains("already"));
        let bad = Job { pattern: "{database}".into(), ..j.clone() };
        assert!(validate(&bad, &conn, &[]).is_err());
        let bad = Job { schedule: Schedule::Daily { time: "25:00".into() }, ..j.clone() };
        assert!(validate(&bad, &conn, &[]).is_err());
        let bad = Job { schedule: Schedule::Weekly { days: vec![], time: "01:00".into() }, ..j.clone() };
        assert!(validate(&bad, &conn, &[]).is_err());
        let bad = Job { databases: vec!["a".into(), "b".into()], pattern: "{timestamp}".into(), ..j };
        assert!(validate(&bad, &conn, &[]).unwrap_err().contains("{database}"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_and_stamps() {
        assert_eq!(file_stamp(1_793_620_800 + 3723), ("2026-11-02".into(), "130203Z".into()));
        let conn = Connection { name: "Prod: shop".into(), ..Connection::default() };
        assert_eq!(file_stem("{connection}-{database}_{timestamp}", &conn, "shop", 0), "Prod_ shop-shop_1970-01-01_000000Z");
        assert_eq!(task_name("a/b"), "\\Tableboat\\Tableboat backup \u{2013} a_b");
        assert_eq!(human_size(1536), "1.5 KB");
    }

    #[test]
    fn windows_task_xml() {
        let mut j = job(Path::new("C:/b"), true, 3);
        j.id = "job-1".into();
        j.name = "Shop & \"stuff\"".into();
        let xml = task_xml(&j, Path::new(r"C:\Apps\Tableboat\tb.exe"), Some(r"PC\yash"));
        assert!(xml.contains("<StartBoundary>2025-01-01T02:30:00</StartBoundary>"));
        assert!(xml.contains("<DaysInterval>1</DaysInterval>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<UserId>PC\\yash</UserId>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StartWhenAvailable>true</StartWhenAvailable>"));
        assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        assert!(xml.contains("<Command>conhost.exe</Command>"));
        assert!(xml.contains("<Arguments>--headless &quot;C:\\Apps\\Tableboat\\tb.exe&quot; backup run job-1</Arguments>"));
        assert!(xml.contains("Shop &amp; _stuff_") || xml.contains("Shop &amp; &quot;stuff&quot;"));
        assert!(!xml.contains("Shop & "), "the name is escaped");
        j.schedule = Schedule::Weekly { days: vec![1, 5], time: "23:05".into() };
        let xml = task_xml(&j, Path::new("tb.exe"), None);
        assert!(xml.contains("<DaysOfWeek><Monday /><Friday /></DaysOfWeek>"));
        assert!(!xml.contains("<UserId>"));
        j.schedule = Schedule::Hourly { every: 6, start: "00:15".into() };
        let xml = task_xml(&j, Path::new("tb.exe"), None);
        assert!(xml.contains("<Interval>PT6H</Interval>") && xml.contains("2025-01-01T00:15:00"));
        let args = schtasks_create_args("\\Tableboat\\x", Path::new("t.xml"));
        assert_eq!(args, ["/Create", "/TN", "\\Tableboat\\x", "/XML", "t.xml", "/F"]);
        assert_eq!(schtasks_delete_args("n"), ["/Delete", "/TN", "n", "/F"]);
    }

    #[test]
    fn macos_plist() {
        let mut j = job(Path::new("/b"), true, 3);
        j.id = "job-1".into();
        let p = launchd_plist(&j, Path::new("/Applications/Tableboat.app/Contents/MacOS/tb"));
        assert!(p.contains("<string>app.tableboat.backup.job-1</string>"));
        assert!(p.contains("<string>/Applications/Tableboat.app/Contents/MacOS/tb</string>\n    <string>backup</string>\n    <string>run</string>\n    <string>job-1</string>"));
        assert!(p.contains("<dict><key>Hour</key><integer>2</integer><key>Minute</key><integer>30</integer></dict>"));
        j.schedule = Schedule::Weekly { days: vec![0, 3], time: "07:00".into() };
        let p = launchd_plist(&j, Path::new("/tb"));
        assert!(p.contains("<key>Weekday</key><integer>0</integer>") && p.contains("<key>Weekday</key><integer>3</integer>"));
        j.schedule = Schedule::Hourly { every: 4, start: "00:00".into() };
        assert!(launchd_plist(&j, Path::new("/tb")).contains("<key>StartInterval</key>\n  <integer>14400</integer>"));
        assert_eq!(launchctl_bootstrap_args("501", Path::new("/x.plist")), ["bootstrap", "gui/501", "/x.plist"]);
        assert_eq!(launchctl_bootout_args("501", "l"), ["bootout", "gui/501/l"]);
    }

    #[test]
    fn store_round_trip_keeps_os_entry() {
        let dir = scratch();
        let conn = Connection { engine: Engine::Sqlite, ..Connection::default() };
        let (_, saved) = upsert(&dir, job(&dir, true, 2), &conn).unwrap();
        assert!(!saved.id.is_empty());
        set_os_entry(&dir, &saved.id, Some("\\Tableboat\\x".into())).unwrap();
        // The dialog sends the job back without (or with a stale) os_entry.
        let edited = Job { name: "Renamed".into(), os_entry: None, ..saved.clone() };
        let (prev, now) = upsert(&dir, edited, &conn).unwrap();
        assert_eq!(prev.unwrap().os_entry.as_deref(), Some("\\Tableboat\\x"));
        assert_eq!(now.os_entry.as_deref(), Some("\\Tableboat\\x"));
        assert_eq!(find(&load_jobs(&dir).unwrap(), "renam").unwrap().id, saved.id);
        remove(&dir, &saved.id).unwrap();
        assert!(load_jobs(&dir).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn runs_a_sqlite_backup_and_keeps_the_last_n() {
        let dir = scratch();
        let out_dir = dir.join("out");
        let conn = sqlite_conn(&dir);
        let (_, j) = upsert(&dir, job(&out_dir, false, 2), &conn).unwrap();
        // A file that isn't this job's must survive retention.
        std::fs::create_dir_all(&out_dir).unwrap();
        let stranger = out_dir.join("main_2000-01-01_000000Z.sql");
        std::fs::write(&stranger, "keep me").unwrap();
        let ctx = RunContext { data_dir: &dir, base: &dir, known_hosts: dir.join("known_hosts") };

        let first = run(&ctx, &j, &conn, &Secrets::default(), &quiet_progress).await;
        assert!(first.ok, "{}", first.message);
        let path = PathBuf::from(&first.files[0].path);
        let sql = std::fs::read_to_string(&path).unwrap();
        assert!(sql.contains("CREATE TABLE") && sql.contains("O''Neil") && sql.contains("users_name"));
        assert!(path.file_name().unwrap().to_string_lossy().starts_with("main_"));
        assert!(path.extension().unwrap() == "sql");

        let mut last = vec![];
        for _ in 0..3 {
            let o = run(&ctx, &j, &conn, &Secrets::default(), &quiet_progress).await;
            assert!(o.ok, "{}", o.message);
            last.push(o.files[0].path.clone());
        }
        let state = load_state(&dir).unwrap().remove(&j.id).unwrap();
        assert_eq!(state.last_ok, Some(true));
        // Runs in the same second reuse a freed name, so compare with what the runs reported.
        let kept: Vec<&str> = state.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(kept, [last[1].as_str(), last[2].as_str()], "keeps the newest 2");
        assert!(stranger.exists(), "files the job didn't write are never touched");
        let ours = std::fs::read_dir(&out_dir).unwrap().flatten().filter(|e| e.path() != stranger).count();
        assert_eq!(ours, 2, "no temporary files left behind");
        assert!(log_tail(&dir, 10).lines().count() == 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gzip_and_failure_keep_old_backups() {
        let dir = scratch();
        let out_dir = dir.join("out");
        let conn = sqlite_conn(&dir);
        let (_, mut j) = upsert(&dir, job(&out_dir, true, 1), &conn).unwrap();
        let ctx = RunContext { data_dir: &dir, base: &dir, known_hosts: dir.join("known_hosts") };
        let o = run(&ctx, &j, &conn, &Secrets::default(), &quiet_progress).await;
        assert!(o.ok, "{}", o.message);
        let gz = PathBuf::from(&o.files[0].path);
        assert!(gz.to_string_lossy().ends_with(".sql.gz"));
        let mut text = String::new();
        flate2::read::GzDecoder::new(std::fs::File::open(&gz).unwrap()).read_to_string(&mut text).unwrap();
        assert!(text.contains("INSERT INTO"));

        // A table that doesn't exist: the run fails, nothing new is written, the old backup stays.
        j.tables = vec!["missing".into()];
        let bad = run(&ctx, &j, &conn, &Secrets::default(), &quiet_progress).await;
        assert!(!bad.ok);
        assert!(gz.exists());
        assert_eq!(std::fs::read_dir(&out_dir).unwrap().count(), 1);
        let state = load_state(&dir).unwrap().remove(&j.id).unwrap();
        assert_eq!(state.last_ok, Some(false));
        assert!(log_tail(&dir, 5).contains("FAILED"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gzip_folder_compresses_each_json_once() {
        let dir = scratch();
        for n in ["a", "b", "c"] {
            std::fs::write(dir.join(format!("{n}.json")), "{\"x\":1}\n").unwrap();
        }
        gzip_folder(&dir).unwrap();
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["a.json.gz", "b.json.gz", "c.json.gz"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_trim_never_splits_a_character() {
        for pad in 0..3 {
            let dir = scratch();
            let line = format!("{}shop: 1 table → C:\\b\\x.sql\n", "é".repeat(pad));
            let big = line.repeat((LOG_MAX as usize / line.len()) + 50);
            std::fs::write(log_path(&dir), &big).unwrap();
            log(&dir, "next → run");
            let text = std::fs::read_to_string(log_path(&dir)).unwrap();
            assert!(text.len() < big.len() && text.ends_with("next → run\n"));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_running_job_is_locked() {
        let dir = scratch();
        let a = Lock::take(&dir, "j").unwrap();
        assert!(Lock::take(&dir, "j").is_err());
        drop(a);
        assert!(Lock::take(&dir, "j").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
