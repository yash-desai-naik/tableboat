//! Commands for exporting tables and databases from the UI (the Export dialog). The work itself is
//! `db::export::export`, shared with nothing window-specific; here it gets progress events, Cancel
//! and "Show in folder".

use crate::db::{self, Sessions};
use db::export::{Cancel, ExportOptions, ExportProgress, ExportSummary, ExportTarget};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, State};

/// Exports running now, by the id the dialog gave them.
static JOBS: LazyLock<Mutex<HashMap<String, Arc<Cancel>>>> = LazyLock::new(Default::default);

/// Files and folders exports wrote in this run of the app: the only paths "Show in folder" opens.
static WRITTEN: LazyLock<Mutex<Vec<PathBuf>>> = LazyLock::new(Default::default);

/// Progress events at most this often (the last one of each table always goes).
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProgressEvent<'a> {
    job_id: &'a str,
    #[serde(flatten)]
    progress: &'a ExportProgress,
}

/// The files an export would write, and which of them already exist.
#[tauri::command]
pub fn export_targets(options: ExportOptions) -> Vec<ExportTarget> {
    db::export::targets(&options)
}

/// Run an export; progress arrives as `export:progress` events carrying `jobId`.
#[tauri::command]
pub async fn export_run(
    app: AppHandle,
    sessions: State<'_, Sessions>,
    runs: State<'_, db::query::Runs>,
    session_id: String,
    job_id: String,
    database: String,
    options: ExportOptions,
) -> Result<ExportSummary, String> {
    let session = sessions.get(&session_id).await?;
    let cancel = Arc::new(Cancel::default());
    JOBS.lock().unwrap().insert(job_id.clone(), cancel.clone());

    let last: Mutex<Option<Instant>> = Mutex::new(None);
    let progress = |p: &ExportProgress| {
        let mut last = last.lock().unwrap();
        if p.done || last.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
            *last = Some(Instant::now());
            let _ = app.emit("export:progress", ProgressEvent { job_id: &job_id, progress: p });
        }
    };
    let hooks = db::export::Hooks { cancel: &cancel, progress: &progress };
    let result = db::export::export(&session, &runs, &database, &options, &hooks).await;
    JOBS.lock().unwrap().remove(&job_id);

    if let Ok(summary) = &result {
        let mut written = WRITTEN.lock().unwrap();
        written.push(summary.path.clone());
        written.extend(summary.files.iter().map(|f| f.path.clone()));
    }
    result
}

/// Stop a running export (its files are removed). False when it had already finished.
#[tauri::command]
pub async fn export_cancel(runs: State<'_, db::query::Runs>, job_id: String) -> Result<bool, String> {
    let cancel = JOBS.lock().unwrap().get(&job_id).cloned();
    let Some(cancel) = cancel else { return Ok(false) };
    cancel.cancel(&runs).await;
    Ok(true)
}

/// Show an exported file selected in Explorer / Finder, or open an exported folder.
#[tauri::command]
pub fn export_reveal(path: String) -> Result<(), String> {
    let path = PathBuf::from(path);
    if !WRITTEN.lock().unwrap().contains(&path) {
        return Err("Only files written by an export can be shown.".into());
    }
    if !path.exists() {
        return Err(format!("{} is no longer there.", path.display()));
    }
    reveal(&path)
}

fn reveal(path: &Path) -> Result<(), String> {
    let dir = path.is_dir();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("explorer.exe");
        if dir {
            cmd.arg(path);
        } else {
            // Explorer wants the quotes around the path only, after the comma.
            cmd.raw_arg(format!("/select,\"{}\"", path.display()));
        }
        // Explorer's exit code is not a success flag: just start it.
        cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if !dir {
            cmd.arg("-R");
        }
        cmd.arg(path).spawn().map(|_| ()).map_err(|e| e.to_string())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = if dir { path } else { path.parent().unwrap_or(path) };
        std::process::Command::new("xdg-open").arg(target).spawn().map(|_| ()).map_err(|e| e.to_string())
    }
}
