//! Commands for syncing tables between connections (the Sync dialog). The work is in
//! `db/sync.rs`; this file opens the sessions, keeps the plans, enforces the safety rules
//! (Danger mode for remote destinations, backups, big deletes) and writes the history.

use crate::conn::model::{Connection, Engine};
use crate::conn::ops::known_hosts;
use crate::conn::secrets;
use crate::conn::store::ConnectionStore;
use crate::db::sync::{self, ApplyOptions, ApplyTable, Ctl, Progress, Side, Status, TablePlan, TableResult};
use crate::db::{self, ServerInfo, SessionHandle, Sessions};
use crate::paths::{data_dir, now_secs, utc_stamp};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use tauri::{Emitter, State, Window};

/// A plan the user can apply: what was planned, between which sessions.
struct PlanRecord {
    window: String,
    source: (String, String),
    dest: (String, String),
    create_missing: bool,
    tables: Vec<TablePlan>,
}

static PLANS: LazyLock<Mutex<HashMap<String, PlanRecord>>> = LazyLock::new(Default::default);
/// Sessions opened by `sync_open`; only these are closed by `sync_close`.
static OPENED: LazyLock<Mutex<std::collections::HashSet<String>>> = LazyLock::new(Default::default);
/// Cancel flags of running plans and applies, by run id.
static RUNS: LazyLock<Mutex<HashMap<String, Arc<AtomicBool>>>> = LazyLock::new(Default::default);

/// Removes the run's cancel flag when the run ends, however it ends.
struct RunGuard(String);
impl Drop for RunGuard {
    fn drop(&mut self) {
        RUNS.lock().unwrap().remove(&self.0);
    }
}

fn start_run(run_id: &str) -> (Arc<AtomicBool>, RunGuard) {
    let flag = Arc::new(AtomicBool::new(false));
    RUNS.lock().unwrap().insert(run_id.to_string(), flag.clone());
    (flag, RunGuard(run_id.to_string()))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncEnd {
    session_id: String,
    connection: Connection,
    server: ServerInfo,
    /// Local (no Danger mode needed) when it's the destination: a SQLite file, or a server on
    /// localhost tagged Local (see `sync::is_local`).
    local: bool,
    databases: Vec<String>,
}

/// Open a connection for the Sync dialog: a session of its own, closed with the dialog (or with
/// the window). Unlike opening a connection in the window, it isn't remembered for the next start.
/// "PASSWORD_REQUIRED" means ask for the password and try again.
#[tauri::command]
pub async fn sync_open(
    window: Window,
    store: State<'_, ConnectionStore>,
    sessions: State<'_, Sessions>,
    id: String,
    password: Option<String>,
) -> Result<SyncEnd, String> {
    let conn = store.get(&id).ok_or("That connection no longer exists.")?;
    if !matches!(conn.engine, Engine::Mysql | Engine::Mariadb | Engine::Sqlite) {
        return Err(format!(
            "{} can't be synced yet. Sync works between MySQL/MariaDB databases, or between SQLite files.",
            conn.engine.label()
        ));
    }
    let mut stored = secrets::load(&id)?;
    if password.is_some() {
        stored.password = password;
    }
    if !conn.save_password && conn.engine != Engine::Sqlite && stored.password.is_none() {
        return Err("PASSWORD_REQUIRED".into());
    }
    let (backend, info, tunnel) = db::open(&conn, &stored, known_hosts()?).await?;
    let session_id = sessions.insert(window.label().to_string(), conn.clone(), info.clone(), backend, tunnel).await;
    OPENED.lock().unwrap().insert(session_id.clone());
    let handle = sessions.get(&session_id).await?;
    let databases = match db::meta::databases(&handle, false).await {
        Ok(d) => d,
        Err(e) => {
            OPENED.lock().unwrap().remove(&session_id);
            sessions.close(&session_id).await;
            return Err(e);
        }
    };
    Ok(SyncEnd { session_id, local: sync::is_local(&conn), connection: conn, server: info, databases })
}

/// Close a session opened by `sync_open`.
#[tauri::command]
pub async fn sync_close(sessions: State<'_, Sessions>, session_id: String) -> Result<(), String> {
    if !OPENED.lock().unwrap().remove(&session_id) {
        return Ok(());
    }
    sessions.close(&session_id).await;
    PLANS.lock().unwrap().retain(|_, p| p.source.0 != session_id && p.dest.0 != session_id);
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanRequest {
    run_id: String,
    source_session: String,
    source_database: String,
    dest_session: String,
    dest_database: String,
    tables: Vec<String>,
    create_missing: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    name: String,
    /// Host and port, or the SQLite file.
    place: String,
    database: String,
    color: String,
    tag: Option<String>,
    local: bool,
}

fn target(c: &Connection, database: &str) -> Target {
    let place = match c.engine {
        Engine::Sqlite => c.file.clone().unwrap_or_default(),
        _ => {
            let ssh = if c.ssh.enabled { format!(" through SSH {}", c.ssh.host) } else { String::new() };
            format!("{}:{}{ssh}", c.host, c.effective_port())
        }
    };
    Target {
        name: c.display_name(),
        place,
        database: database.to_string(),
        color: c.color.clone(),
        tag: c.tag.clone(),
        local: sync::is_local(c),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanResponse {
    plan_id: String,
    source: Target,
    destination: Target,
    tables: Vec<TablePlan>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ProgressEvent {
    run_id: String,
    #[serde(flatten)]
    progress: Progress,
}

fn emitter(window: &Window, run_id: &str) -> impl Fn(Progress) + Send + Sync + use<> {
    let window = window.clone();
    let run_id = run_id.to_string();
    move |progress| {
        let _ = window.emit_to(window.label(), "sync:progress", ProgressEvent { run_id: run_id.clone(), progress });
    }
}

async fn sides(sessions: &Sessions, source: &str, dest: &str) -> Result<(SessionHandle, SessionHandle), String> {
    Ok((sessions.get(source).await?, sessions.get(dest).await?))
}

/// The dry run. Nothing is written; the plan is kept so that Apply can use it.
#[tauri::command]
pub async fn sync_plan(window: Window, sessions: State<'_, Sessions>, request: PlanRequest) -> Result<PlanResponse, String> {
    if request.tables.is_empty() {
        return Err("Choose at least one table.".into());
    }
    let (src, dst) = sides(&sessions, &request.source_session, &request.dest_session).await?;
    let (cancel, _guard) = start_run(&request.run_id);
    let progress = emitter(&window, &request.run_id);
    let ctl = Ctl { cancel: &cancel, progress: &progress, page: sync::PAGE, page_bytes: sync::PAGE_BYTES };
    let tables = sync::plan(
        Side { session: &src, database: &request.source_database },
        Side { session: &dst, database: &request.dest_database },
        &request.tables,
        request.create_missing,
        &ctl,
    )
    .await?;
    let plan_id = uuid::Uuid::new_v4().to_string();
    let response = PlanResponse {
        plan_id: plan_id.clone(),
        source: target(&src.connection, &request.source_database),
        destination: target(&dst.connection, &request.dest_database),
        tables: tables.clone(),
    };
    let mut plans = PLANS.lock().unwrap();
    // One plan per window: a new plan replaces the last one.
    plans.retain(|_, p| p.window != window.label());
    plans.insert(
        plan_id,
        PlanRecord {
            window: window.label().to_string(),
            source: (request.source_session, request.source_database),
            dest: (request.dest_session, request.dest_database),
            create_missing: request.create_missing,
            tables,
        },
    );
    Ok(response)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyRequest {
    run_id: String,
    plan_id: String,
    /// Danger mode is on (needed for a remote destination).
    danger: bool,
    /// The destination's name, typed by the user (remote destinations).
    confirm: Option<String>,
    /// Back up the destination tables first (always done for remote destinations).
    backup: bool,
    /// The user confirmed tables losing more than half (or all) of their rows.
    allow_big_deletes: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyResponse {
    tables: Vec<TableResult>,
    /// The backup of the destination tables, when one was made.
    backup: Option<String>,
    /// Set when the history couldn't be written (the sync itself succeeded).
    history_error: Option<String>,
}

/// Back up the destination tables that exist (structure and rows) before anything changes.
async fn backup(dst: &SessionHandle, database: &str, tables: Vec<String>) -> Result<PathBuf, String> {
    let dir = data_dir()?.join("sync-backups");
    std::fs::create_dir_all(&dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    let path = dir.join(sync::backup_file_name(&dst.connection.display_name(), database, now_secs()));
    let opts = db::export::DumpOptions { tables: Some(tables), data: true, ..Default::default() };
    db::export::dump(dst, &db::query::Runs::default(), database, &path, &opts).await?;
    Ok(path)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoryEntry<'a> {
    time: String,
    unix: u64,
    source: Target,
    destination: Target,
    tables: &'a [TableResult],
    backup: Option<String>,
}

/// One JSON line per applied sync in `sync-history.jsonl`.
fn append_history(entry: &HistoryEntry<'_>) -> Result<(), String> {
    let path = data_dir()?.join("sync-history.jsonl");
    let line = serde_json::to_string(entry).map_err(|e| e.to_string())?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("Could not write {}: {e}", path.display()))?;
    writeln!(f, "{line}").map_err(|e| format!("Could not write {}: {e}", path.display()))
}

/// Apply a plan: the safety rules first, then the backup, then the sync in one transaction.
#[tauri::command]
pub async fn sync_apply(window: Window, sessions: State<'_, Sessions>, request: ApplyRequest) -> Result<ApplyResponse, String> {
    let (source, dest, create_missing, planned) = {
        let plans = PLANS.lock().unwrap();
        let p = plans
            .get(&request.plan_id)
            .filter(|p| p.window == window.label())
            .ok_or("This plan is out of date. Plan again.")?;
        (p.source.clone(), p.dest.clone(), p.create_missing, p.tables.clone())
    };
    let (src, dst) = sides(&sessions, &source.0, &dest.0).await?;
    let conn = &dst.connection;

    // Remote destinations need Danger mode and the name typed; big deletes need a confirmation.
    let make_backup = sync::check_apply(
        conn,
        &planned,
        request.danger,
        request.confirm.as_deref(),
        request.backup,
        request.allow_big_deletes,
    )?;
    // Only tables with planned changes (or to create) are applied and backed up.
    let tables = sync::to_apply(&planned);

    let (cancel, _guard) = start_run(&request.run_id);
    let backup_path = if make_backup {
        let existing: Vec<String> = tables.iter().filter(|t| t.status == Status::Sync).map(|t| t.dest_table.clone()).collect();
        if existing.is_empty() {
            None
        } else {
            let path = backup(&dst, &dest.1, existing)
                .await
                .map_err(|e| format!("The backup of the destination failed, so nothing was changed: {e}"))?;
            Some(path.to_string_lossy().into_owned())
        }
    } else {
        None
    };
    if cancel.load(Ordering::SeqCst) {
        return Err("Cancelled. Nothing was changed.".into());
    }

    let progress = emitter(&window, &request.run_id);
    let ctl = Ctl { cancel: &cancel, progress: &progress, page: sync::PAGE, page_bytes: sync::PAGE_BYTES };
    let order: Vec<ApplyTable> = tables
        .iter()
        .map(|t| ApplyTable { table: t.table.clone(), exact: t.exact, planned_deletes: t.counts.delete })
        .collect();
    let opts = ApplyOptions { create_missing, allow_big_deletes: request.allow_big_deletes };
    let result = sync::apply(
        Side { session: &src, database: &source.1 },
        Side { session: &dst, database: &dest.1 },
        &order,
        &opts,
        &ctl,
    )
    .await;
    let results = match result {
        Ok(r) => r,
        Err(e) => {
            return Err(match &backup_path {
                Some(p) => format!("{e}\n\nThe backup made before the sync: {p}"),
                None => e,
            });
        }
    };
    PLANS.lock().unwrap().remove(&request.plan_id);
    // The destination's tables changed: its object list (row counts, new tables) is stale.
    db::meta::clear(&dst).await;

    let now = now_secs();
    let entry = HistoryEntry {
        time: utc_stamp(now),
        unix: now,
        source: target(&src.connection, &source.1),
        destination: target(conn, &dest.1),
        tables: &results,
        backup: backup_path.clone(),
    };
    let history_error = append_history(&entry).err();
    Ok(ApplyResponse { tables: results, backup: backup_path, history_error })
}

/// Stop a running plan or apply; an apply rolls back.
#[tauri::command]
pub fn sync_cancel(run_id: String) {
    if let Some(flag) = RUNS.lock().unwrap().get(&run_id) {
        flag.store(true, Ordering::SeqCst);
    }
}

/// Show the folder with the automatic backups made before syncs.
#[tauri::command]
pub fn sync_open_backups() -> Result<(), String> {
    let dir = data_dir()?.join("sync-backups");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let program = if cfg!(windows) {
        "explorer.exe"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(program).arg(&dir).spawn().map(|_| ()).map_err(|e| e.to_string())
}
