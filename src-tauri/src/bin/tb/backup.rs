//! `tb backup`: the scheduled backup jobs made in the app. The OS scheduler runs
//! `tb backup run <id>` for each enabled job.

use crate::cli::Fmt;
use crate::cmds::Ctx;
use crate::{out, term};
use std::process::ExitCode;
use tableboat_core::conn::{ops, secrets};
use tableboat_core::db::backup::{self, RunContext};
use tableboat_core::db::results;
use tableboat_core::paths;

pub fn list(ctx: &Ctx, format: Option<Fmt>) -> Result<ExitCode, String> {
    let dir = paths::data_dir()?;
    let jobs = backup::load_jobs(&dir)?;
    let mut states = backup::load_state(&dir)?;
    let rows = jobs
        .iter()
        .map(|j| {
            let s = states.remove(&j.id).unwrap_or_default();
            let conn = ctx.store.get(&j.connection_id).map(|c| c.display_name()).unwrap_or_else(|| "(deleted)".into());
            let result = match s.last_ok {
                Some(true) => "ok".to_string(),
                Some(false) => format!("failed: {}", s.last_message.as_deref().unwrap_or("").lines().next().unwrap_or("")),
                None => String::new(),
            };
            vec![
                Some(j.name.clone()),
                Some(conn),
                Some(j.databases.join(", ")),
                Some(if j.enabled { j.schedule.describe() } else { "off".into() }),
                s.last_run.map(paths::utc_stamp),
                Some(result).filter(|r| !r.is_empty()),
                s.last_size.map(backup::human_size),
                Some(j.id.clone()),
            ]
        })
        .collect();
    let rs = out::list(&["name", "connection", "databases", "schedule", "last run", "result", "size", "id"], rows, &[]);
    out::print(&rs, out::pick(format), results::Dialect::Mysql, Some("backups"), false)?;
    if jobs.is_empty() && term::stdout_is_terminal() {
        eprintln!("No backup jobs yet. Add one in the app: Scheduled Backups… in the command palette.");
    }
    Ok(ExitCode::SUCCESS)
}

/// Run a job now. Exit code 1 when any of its databases failed (the error is also recorded
/// for the app and in the run log).
pub async fn run(ctx: &Ctx, query: &str) -> Result<ExitCode, String> {
    let dir = paths::data_dir()?;
    let jobs = backup::load_jobs(&dir)?;
    let job = backup::find(&jobs, query)?.clone();
    // A scheduled run has no console: failures before the run starts are recorded too.
    let prepared = (|| {
        let conn = ctx.store.get(&job.connection_id).ok_or_else(|| format!("The connection of \"{}\" was deleted.", job.name))?;
        let secrets = secrets::load(&conn.id)?;
        Ok::<_, String>((conn, secrets, ops::known_hosts()?))
    })();
    let (conn, secrets, known_hosts) = match prepared {
        Ok(v) => v,
        Err(e) => {
            backup::record_failure(&dir, &job, &e);
            return Err(e);
        }
    };
    let base = backup::default_base(&dir);
    let run_ctx = RunContext { data_dir: &dir, base: &base, known_hosts };
    let progress = |text: String| eprintln!("{}", term::dim(&text));
    let outcome = backup::run(&run_ctx, &job, &conn, &secrets, &progress).await;
    for line in outcome.message.lines() {
        println!("{line}");
    }
    if outcome.removed > 0 {
        println!("Removed {} older backup{} (keep last {}).", outcome.removed, if outcome.removed == 1 { "" } else { "s" }, job.keep);
    }
    if outcome.ok {
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!("{} \"{}\" failed.", term::red("tb:"), job.name);
        Ok(ExitCode::FAILURE)
    }
}

pub fn log(lines: usize) -> Result<ExitCode, String> {
    let dir = paths::data_dir()?;
    let text = backup::log_tail(&dir, lines);
    if text.is_empty() {
        eprintln!("No backups have run yet ({}).", backup::log_path(&dir).display());
    } else {
        println!("{text}");
    }
    Ok(ExitCode::SUCCESS)
}
