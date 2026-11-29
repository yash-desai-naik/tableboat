//! Commands for scheduled local backups (the Backups dialog). The work is in `db::backup`,
//! shared with `tb backup`.

use crate::conn::model::Connection;
use crate::conn::ops::known_hosts;
use crate::conn::secrets;
use crate::conn::store::ConnectionStore;
use crate::db::backup::{self, Job, RunContext, RunOutcome, RunState};
use crate::paths::data_dir;
use serde::Serialize;
use tauri::{Emitter, State, Window};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobView {
    pub job: Job,
    pub state: RunState,
    /// The connection's name ("(deleted connection)" when it's gone).
    pub connection_name: String,
    /// Why it can't run, when its connection no longer allows it.
    pub problem: Option<String>,
    /// The folder of its first database.
    pub folder: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupList {
    pub jobs: Vec<JobView>,
    /// "windows", "macos" or "none".
    pub scheduler: &'static str,
    /// Where backups go when a job has no folder of its own.
    pub default_base: String,
    pub log_path: String,
}

fn connection(store: &ConnectionStore, id: &str) -> Result<Connection, String> {
    store.get(id).ok_or_else(|| "That connection no longer exists.".to_string())
}

#[tauri::command]
pub fn backup_list(store: State<'_, ConnectionStore>) -> Result<BackupList, String> {
    let dir = data_dir()?;
    let base = backup::default_base(&dir);
    let mut states = backup::load_state(&dir)?;
    let jobs = backup::load_jobs(&dir)?
        .into_iter()
        .map(|job| {
            let conn = store.get(&job.connection_id);
            let folder = match (&conn, job.databases.first()) {
                (Some(c), Some(db)) => backup::destination(&job, c, db, &base).display().to_string(),
                _ => job.folder.clone(),
            };
            JobView {
                state: states.remove(&job.id).unwrap_or_default(),
                connection_name: conn.as_ref().map(|c| c.display_name()).unwrap_or_else(|| "(deleted connection)".into()),
                problem: match &conn {
                    Some(c) => backup::unschedulable(c),
                    None => Some("Its connection was deleted.".into()),
                },
                folder,
                job,
            }
        })
        .collect();
    Ok(BackupList {
        jobs,
        scheduler: backup::scheduler_kind(),
        default_base: base.display().to_string(),
        log_path: backup::log_path(&dir).display().to_string(),
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveResult {
    pub id: String,
    /// Saved, but something about the schedule needs the user's attention.
    pub note: Option<String>,
}

/// Save a new or edited job and update its scheduled task.
#[tauri::command]
pub async fn backup_save(store: State<'_, ConnectionStore>, job: Job) -> Result<SaveResult, String> {
    let dir = data_dir()?;
    let conn = connection(&store, &job.connection_id)?;
    let (previous, saved) = backup::upsert(&dir, job, &conn)?;
    // schtasks / launchctl take a moment: not on the UI thread.
    let id = saved.id.clone();
    let note = tokio::task::spawn_blocking(move || backup::os_sync(&dir, previous.as_ref(), &saved))
        .await
        .map_err(|e| e.to_string())?;
    Ok(SaveResult { id, note })
}

/// Delete a job and its scheduled task. Its backup files are kept.
#[tauri::command]
pub async fn backup_delete(id: String) -> Result<Option<String>, String> {
    let dir = data_dir()?;
    let job = backup::remove(&dir, &id)?;
    tokio::task::spawn_blocking(move || backup::os_remove(&job)).await.map_err(|e| e.to_string())
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    job_id: String,
    text: String,
}

/// "Run now": the same run as the scheduled one, in this process. Progress goes to the window
/// as `backup:progress` events.
#[tauri::command]
pub async fn backup_run(window: Window, store: State<'_, ConnectionStore>, id: String) -> Result<RunOutcome, String> {
    let dir = data_dir()?;
    let jobs = backup::load_jobs(&dir)?;
    let job = backup::find(&jobs, &id)?.clone();
    let prepared = connection(&store, &job.connection_id).and_then(|c| Ok((secrets::load(&c.id)?, known_hosts()?, c)));
    let (secrets, known_hosts, conn) = prepared.inspect_err(|e| backup::record_failure(&dir, &job, e))?;
    let base = backup::default_base(&dir);
    let ctx = RunContext { data_dir: &dir, base: &base, known_hosts };
    let job_id = job.id.clone();
    let progress = move |text: String| {
        let _ = window.emit_to(window.label(), "backup:progress", Progress { job_id: job_id.clone(), text });
    };
    Ok(backup::run(&ctx, &job, &conn, &secrets, &progress).await)
}

/// Open a job's backup folder (its first database's) in Explorer or Finder.
#[tauri::command]
pub fn backup_open_folder(store: State<'_, ConnectionStore>, id: String) -> Result<(), String> {
    let dir = data_dir()?;
    let jobs = backup::load_jobs(&dir)?;
    let job = backup::find(&jobs, &id)?;
    let conn = connection(&store, &job.connection_id)?;
    let db = job.databases.first().ok_or("This job has no database.")?;
    let folder = backup::destination(job, &conn, db, &backup::default_base(&dir));
    std::fs::create_dir_all(&folder).map_err(|e| format!("Could not create {}: {e}", folder.display()))?;
    let program = if cfg!(windows) {
        "explorer.exe"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(program).arg(&folder).spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// The newest lines of the run log (scheduled and manual runs).
#[tauri::command]
pub fn backup_log() -> Result<String, String> {
    Ok(backup::log_tail(&data_dir()?, 200))
}
