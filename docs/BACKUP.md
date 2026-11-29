# Scheduled backups

Tableboat can save copies of your databases on this computer on a schedule: every day, on some
days of the week, or every few hours. The backups are made by Windows Task Scheduler or macOS
launchd starting the `tb` command line, so they run **with the app closed**, and the app itself
does nothing in the background.

A backup only **reads** the database. Nothing on the server is changed.

## Make a backup job

Open **Scheduled Backups…** from the command palette (Database), or right-click a database in the
sidebar › **Back Up Regularly…**. **Add Backup** opens the form with the current connection and
database filled in:

- **Connection, databases**: one or more databases (schemas) of a connection. On the connection
  you're connected to you pick them from a list; for another connection, type the names separated
  by commas. SQLite: `main`.
- **Tables / Collections**: leave empty for all, or list some (only with one database).
- **Include the data**: off saves only the structure (CREATE statements).
- **Schedule**: daily at a time, weekly on chosen days at a time, or every N hours from a start
  time. Times are this computer's local time.
- **Folder**: empty uses the default folder (below), or choose your own.
- **File name**: a pattern with `{database}`, `{connection}`, `{timestamp}`, `{date}` and `{time}`.
  It must contain `{timestamp}` (or `{date}` and `{time}`). The time in file names is **UTC**,
  e.g. `shop_2026-11-29_210000Z.sql.gz`.
- **Compress (.gz)**: on by default; SQL scripts usually shrink 5-10×.
- **Keep the last N**: after each successful run, older backups **made by this job** are deleted,
  N per database. Tableboat only deletes files this job recorded writing, never anything else in the
  folder. 0 keeps everything. A failed run never deletes anything.
- **Run on this schedule**: off keeps the job but removes its scheduled task (Run Now still works).

Connections that **ask for their password every time** can't be backed up on a schedule, because
nobody is there to type it. Edit the connection and save its password first. Saved passwords stay
in Windows Credential Manager / the macOS Keychain, where the scheduled run reads them.

The list shows each job's last run (result, time, size), the next run, and the full error if the
last run failed. **Run Now** runs the job at once, in the app, with progress; **Open Folder** shows
the files. **Show run log** shows the run log, which has every scheduled and manual run.

## What a backup is

| Engine | Backup |
|---|---|
| MySQL, MariaDB | one SQL script per database: `DROP`/`CREATE TABLE`, `INSERT`s, views, routines and triggers (the same as `tb dump`) |
| SQLite | one SQL script: tables, rows, indexes, triggers, views |
| MongoDB | a folder per database with one file per collection, one document per line in canonical Extended JSON (`mongoexport --jsonFormat=canonical` format); with compression each file is `.json.gz` |

Each backup is written under a temporary name (starting with a dot) and renamed when it's
complete, so a file with the final name is always a whole backup. Big tables are read in chunks
and streamed to disk, so memory stays small.

## Where the files go

- Default: `~/.tableboat/backups/<connection>/<database>/` (Windows:
  `%USERPROFILE%\.tableboat\backups\…`).
- A job with its own folder writes all its databases there.
- When `TABLEBOAT_DATA_DIR` is set: `<data folder>/backups/<connection>/<database>/`.

Tableboat's own files about backups are in the data folder (`%APPDATA%\Tableboat`, or
`~/Library/Application Support/Tableboat`):

- `backups.json`: the jobs;
- `backup-state/<job id>.json`: each job's last result and the backups it made (used by "keep
  last N");
- `backup-runs.log`: one line per run (trimmed automatically).

Deleting a job removes its scheduled task but **keeps its backup files**.

## Restore

Restore into a **test or local database first** and check it, before touching anything else. A
backup script starts each table with `DROP TABLE IF EXISTS`, so running it replaces those tables.

Unpack a `.gz` first if needed: `gzip -dk shop_….sql.gz` (macOS, Git Bash), or 7-Zip on Windows.

- **In Tableboat**: open the `.sql` file in a SQL editor tab on the target connection and run all.
- **tb**: `tb query "<connection>" -d <database> -i shop_….sql` (handles the `DELIMITER` blocks of
  routines and triggers).
- **MySQL / MariaDB**: `mysql -h host -u user -p shop < shop_….sql`, or straight from the archive:
  `gunzip -c shop_….sql.gz | mysql -h host -u user -p shop`.
- **SQLite**: `sqlite3 restored.sqlite < main_….sql` (into a new file), or `.read main_….sql` in
  the `sqlite3` shell.
- **MongoDB**: one collection at a time with `mongoimport`, e.g.
  `mongoimport --uri "mongodb://…/shop" --collection users --file users.json`
  (add `--drop` to replace the collection). For `.json.gz` files:
  `gunzip -c users.json.gz | mongoimport --uri "mongodb://…/shop" --collection users`.
  Indexes are not part of the backup; create them again if needed.

## How the schedule works

### Windows

Saving a job creates a task named **Tableboat backup – <job name>** in a **Tableboat** folder of
Task Scheduler (open `taskschd.msc` › Task Scheduler Library › Tableboat). The task:

- runs `conhost.exe --headless "…\tb.exe" backup run <job id>`, so no window appears;
- runs as you, **only while you're signed in** (that's what lets it read the saved passwords);
  no administrator rights are needed;
- runs a backup that was missed while the PC was off as soon as it can, also on battery;
- never runs twice at the same time.

Renaming a job replaces its task; turning it off or deleting it removes the task.

### macOS

Saving a job writes `~/Library/LaunchAgents/app.tableboat.backup.<job id>.plist` and loads it with
`launchctl bootstrap gui/<your uid>`. It runs `tb backup run <job id>` at the chosen times
(`StartCalendarInterval`); a run missed while the Mac was asleep happens when it wakes. "Every N
hours" counts from when the agent was loaded. Turning the job off or deleting it unloads the agent
(`launchctl bootout`) and removes the file.

### `tb`

`tb backup list`, `tb backup run <job>` and `tb backup log` work the same as the app; see
[CLI.md](CLI.md). `tb backup run` exits with code 1 when any database failed.

## Troubleshooting

- **"Saved, but not scheduled: …"**: the job is saved; the scheduler refused it. The message says
  why. Check that `tb.exe` (or `tb`) is next to the app: it's installed with it; in a development
  build run `cargo build --bin tb` once.
- **The task exists but nothing happens**: in Task Scheduler, select the task and look at its
  **History** tab (enable "All Tasks History" in the right pane if it's empty) to see whether it
  started. Run it by hand from a terminal to see the error: `tb backup run "<job name>"`.
- **Task Scheduler says a failed backup succeeded (0x0)**: on Windows the task starts `tb` through
  `conhost.exe --headless` so no window opens, and conhost always reports 0. Whether a backup
  worked is shown in the Backups list and by `tb backup list` / `tb backup log`, not by Task
  Scheduler's Last Run Result.
- **The last run failed**: the error is in the Backups list (and in `tb backup list`,
  `tb backup log`). Typical causes: the server or VPN/SSH host wasn't reachable at that time, the
  password changed (save the new one in the connection), or the folder isn't writable.
- **"This backup is already running."**: another run of the same job is still going (the schedule
  and Run Now together). If a run was killed, the lock clears itself after 12 hours, or delete
  `backup-<job id>.lock` in the data folder.
- **A console window flashes**: older Windows versions don't support `conhost.exe --headless`.
  Update Windows, or open the task's **Actions** and change it to run `tb.exe` directly
  (with `backup run <job id>` as the arguments).
- **macOS asks for Keychain access**: the scheduled `tb` reads the connection's saved password from
  the login keychain. Choose **Always Allow** once.
- **Nothing is scheduled while testing**: with `TABLEBOAT_DATA_DIR` or `TABLEBOAT_NO_SCHEDULER`
  set, jobs are saved without a scheduled task on purpose.
