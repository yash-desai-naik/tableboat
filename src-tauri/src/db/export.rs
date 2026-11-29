//! Exports shared by the `tb` command line and Claude's app tools: a table, collection or query
//! to a file, and a whole database as a SQL script (MySQL, SQLite) or a folder with one JSON file
//! per collection (MongoDB).
//!
//! Dumps read each table in chunks, so memory stays small however big the database is.

use super::meta::{self, ObjectKind, quote_mysql, quote_sqlite};
use super::query::{self, RunOptions, Runs};
use super::results::{self, Format, ResultSet};
use super::{Backend, SessionHandle};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Rows read per query while dumping.
const CHUNK: usize = 5_000;
/// Rows per INSERT statement in a dump.
const ROWS_PER_INSERT: usize = 200;

/// The export format for a file name (`asked` overrides): csv, tsv, json, md, sql, xlsx.
pub fn format_for(path: &Path, asked: Option<&str>) -> Result<Format, String> {
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    let name = asked.map(str::to_ascii_lowercase).or(ext);
    Ok(match name.as_deref() {
        Some("csv") => Format::CsvHeader,
        Some("tsv" | "txt") => Format::TsvHeader,
        Some("json") => Format::Json,
        Some("md" | "markdown") => Format::Markdown,
        Some("sql") => Format::Insert,
        Some("xlsx") => Format::Xlsx,
        _ => {
            return Err(format!(
                "Can't tell the format from \"{}\": use .csv, .tsv, .json, .xlsx, .md or .sql.",
                path.display()
            ));
        }
    })
}

/// The dialect INSERT statements are written in.
pub fn dialect(session: &SessionHandle) -> results::Dialect {
    match session.backend {
        Backend::Sqlite(_) => results::Dialect::Sqlite,
        _ => results::Dialect::Mysql,
    }
}

/// The statement that reads a whole table or collection (`limit` rows at most).
pub fn table_query(session: &SessionHandle, database: Option<&str>, table: &str, limit: Option<usize>) -> String {
    let limit = limit.map(|n| n.to_string());
    match session.backend {
        Backend::Mongo(_) => {
            let base = format!("db.getCollection({}).find({{}})", serde_json::to_string(table).unwrap_or_default());
            limit.map(|n| format!("{base}.limit({n})")).unwrap_or(base)
        }
        Backend::Sqlite(_) => {
            let qual = database.map(|d| format!("{}.", quote_sqlite(d))).unwrap_or_default();
            format!("SELECT * FROM {qual}{}{}", quote_sqlite(table), limit.map(|n| format!(" LIMIT {n}")).unwrap_or_default())
        }
        Backend::Mysql(_) => {
            let qual = database.map(|d| format!("{}.", quote_mysql(d))).unwrap_or_default();
            format!("SELECT * FROM {qual}{}{}", quote_mysql(table), limit.map(|n| format!(" LIMIT {n}")).unwrap_or_default())
        }
    }
}

async fn read(session: &SessionHandle, runs: &Runs, database: Option<&str>, sql: String, max_rows: usize) -> Result<ResultSet, String> {
    read_as(session, runs, database, sql, max_rows, &uuid::Uuid::new_v4().to_string()).await
}

/// `read` under a run id the caller knows (so Cancel can stop it).
async fn read_as(session: &SessionHandle, runs: &Runs, database: Option<&str>, sql: String, max_rows: usize, id: &str) -> Result<ResultSet, String> {
    let opts = RunOptions {
        // SQLite statements name their schema themselves.
        database: database.filter(|_| !matches!(session.backend, Backend::Sqlite(_))).map(str::to_string),
        max_rows,
        use_pool: true,
        stop_on_error: true,
    };
    let mut outcomes = query::run(session, runs, id, vec![sql], opts).await?;
    let o = outcomes.pop().ok_or("Nothing ran.")?;
    if let Some(e) = o.error {
        return Err(e);
    }
    o.result.ok_or_else(|| "That statement returned no rows to export.".to_string())
}

/// Run `sql` and write all its rows (up to `max_rows`) to `path`. `table` names the table in
/// INSERT statements. Returns the number of rows written.
pub async fn query_to_file(
    session: &SessionHandle,
    runs: &Runs,
    database: Option<&str>,
    sql: String,
    table: Option<&str>,
    path: &Path,
    format: Format,
    max_rows: usize,
) -> Result<usize, String> {
    let rs = read(session, runs, database, sql, max_rows).await?;
    results::export_file(&rs, path, format, dialect(session), table)
}

#[derive(Default)]
pub struct DumpOptions {
    /// Only these tables (or collections); `None` = all.
    pub tables: Option<Vec<String>>,
    /// Include the rows (otherwise only the structure).
    pub data: bool,
}

#[derive(Debug, Default)]
pub struct DumpStats {
    /// MongoDB: these are collections.
    pub collections: bool,
    pub tables: usize,
    pub views: usize,
    pub routines: usize,
    pub rows: u64,
    /// The file written (SQL), or the folder with one file per collection (MongoDB).
    pub path: PathBuf,
}

impl DumpStats {
    pub fn describe(&self) -> String {
        let what = if self.collections { "collection" } else { "table" };
        let mut parts = vec![format!("{} {what}{}", self.tables, if self.tables == 1 { "" } else { "s" })];
        if self.views > 0 {
            parts.push(format!("{} view{}", self.views, if self.views == 1 { "" } else { "s" }));
        }
        if self.routines > 0 {
            parts.push(format!("{} routine/trigger{}", self.routines, if self.routines == 1 { "" } else { "s" }));
        }
        let unit = if self.collections { "document" } else { "row" };
        parts.push(format!("{} {unit}{}", self.rows, if self.rows == 1 { "" } else { "s" }));
        parts.join(", ")
    }
}

/// Dump a whole database: a SQL script (MySQL, SQLite) or, for MongoDB, a folder at `path` with
/// one JSON file per collection. A failed dump removes what it had written.
pub async fn dump(session: &SessionHandle, runs: &Runs, database: &str, path: &Path, opts: &DumpOptions) -> Result<DumpStats, String> {
    let result = match session.backend {
        Backend::Mongo(_) => dump_mongo(session, runs, database, path, opts).await,
        _ => dump_sql(session, runs, database, path, opts).await,
    };
    if result.is_err() && !matches!(session.backend, Backend::Mongo(_)) {
        let _ = std::fs::remove_file(path);
    }
    result
}

fn wanted(opts: &DumpOptions, name: &str) -> bool {
    opts.tables.as_ref().is_none_or(|list| list.iter().any(|t| t == name))
}

fn io(path: &Path) -> impl Fn(std::io::Error) -> String + '_ {
    move |e| format!("Could not write {}: {e}", path.display())
}

async fn dump_sql(session: &SessionHandle, runs: &Runs, database: &str, path: &Path, opts: &DumpOptions) -> Result<DumpStats, String> {
    let script = ScriptOptions {
        tables: opts.tables.clone(),
        structure: true,
        data: opts.data,
        drop_existing: true,
        rows_per_insert: ROWS_PER_INSERT,
        routines: opts.tables.is_none(),
    };
    let cancel = Cancel::default();
    script_sql(session, runs, database, path, &script, &Hooks { cancel: &cancel, progress: &|_| {} }).await
}

// ---------- exports from the app's Export dialog ----------

/// What a SQL script holds (`dump` writes structure and data, with DROP statements).
pub struct ScriptOptions {
    /// Only these tables and views; `None` = all.
    pub tables: Option<Vec<String>>,
    /// CREATE statements (and indexes, views, routines).
    pub structure: bool,
    /// INSERT statements with the rows.
    pub data: bool,
    /// DROP … IF EXISTS before each CREATE.
    pub drop_existing: bool,
    pub rows_per_insert: usize,
    /// MySQL functions, procedures and triggers (SQLite indexes and triggers always come with
    /// their tables).
    pub routines: bool,
}

/// Rows written so far, reported while an export runs.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportProgress {
    pub table: String,
    /// 0-based position of the table in the export, of `count`.
    pub index: usize,
    pub count: usize,
    /// Rows (or documents) of this table written so far.
    pub rows: u64,
    /// This table is finished.
    pub done: bool,
}

/// Stops an export between pages, and the page query that is running.
#[derive(Default)]
pub struct Cancel {
    flag: AtomicBool,
    run: std::sync::Mutex<Option<String>>,
    /// Wakes a MongoDB export waiting for the server's next batch.
    wake: tokio::sync::Notify,
}

impl Cancel {
    pub fn is_set(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    pub async fn cancel(&self, runs: &Runs) {
        self.flag.store(true, Ordering::SeqCst);
        self.wake.notify_one();
        let id = self.run.lock().unwrap().clone();
        if let Some(id) = id {
            runs.cancel(&id).await;
        }
    }
}

/// The error an export returns when it was cancelled.
pub const CANCELLED: &str = "Export cancelled.";

/// How a long export reports progress and is stopped.
pub struct Hooks<'a> {
    pub cancel: &'a Cancel,
    pub progress: &'a (dyn Fn(&ExportProgress) + Send + Sync),
}

/// Rows `offset..offset+CHUNK` of a table or view, under a run id Cancel can stop.
async fn page(session: &SessionHandle, runs: &Runs, database: &str, table: &str, offset: usize, cancel: &Cancel) -> Result<ResultSet, String> {
    if cancel.is_set() {
        return Err(CANCELLED.into());
    }
    let sql = format!("{} LIMIT {CHUNK} OFFSET {offset}", table_query(session, Some(database), table, None));
    let id = uuid::Uuid::new_v4().to_string();
    *cancel.run.lock().unwrap() = Some(id.clone());
    let rs = read_as(session, runs, Some(database), sql, CHUNK, &id).await;
    *cancel.run.lock().unwrap() = None;
    if cancel.is_set() {
        return Err(CANCELLED.into());
    }
    rs.map_err(|e| format!("Reading {table}: {e}"))
}

/// Every row of a table or view, page by page: `each` gets each page and returns false to stop
/// early. Returns the rows read.
async fn each_page(
    session: &SessionHandle,
    runs: &Runs,
    database: &str,
    table: &str,
    (index, count): (usize, usize),
    hooks: &Hooks<'_>,
    mut each: impl FnMut(&ResultSet) -> Result<bool, String>,
) -> Result<u64, String> {
    let mut offset = 0usize;
    let mut rows = 0u64;
    loop {
        let rs = page(session, runs, database, table, offset, hooks.cancel).await?;
        let n = rs.visible_len();
        let more = each(&rs)?;
        rows += n as u64;
        offset += n;
        (hooks.progress)(&ExportProgress { table: table.to_string(), index, count, rows, done: false });
        if n < CHUNK || !more {
            break;
        }
    }
    Ok(rows)
}

/// A SQL script (MySQL, SQLite) of the tables and views in `opts`, read in pages.
pub async fn script_sql(
    session: &SessionHandle,
    runs: &Runs,
    database: &str,
    path: &Path,
    opts: &ScriptOptions,
    hooks: &Hooks<'_>,
) -> Result<DumpStats, String> {
    let mysql = matches!(session.backend, Backend::Mysql(_));
    let wanted = |name: &str| opts.tables.as_ref().is_none_or(|list| list.iter().any(|t| t == name));
    let objects = meta::objects(session, database, true).await?;
    if let Some(list) = &opts.tables {
        if let Some(missing) = list.iter().find(|t| !objects.iter().any(|o| &o.name == *t)) {
            return Err(format!("There's no table \"{missing}\" in {database}."));
        }
    }
    let file = std::fs::File::create(path).map_err(io(path))?;
    let mut out = std::io::BufWriter::new(file);
    let mut stats = DumpStats { path: path.to_path_buf(), ..Default::default() };
    let q = |s: &str| if mysql { quote_mysql(s) } else { quote_sqlite(s) };
    let what = match (opts.structure, opts.data) {
        (true, true) => "Structure and data.",
        (true, false) => "Structure only.",
        _ => "Data only.",
    };

    writeln!(
        out,
        "-- Tableboat dump of {} ({} {}), {}\n-- {what}\n",
        q(database),
        session.info.product,
        session.info.version,
        crate::paths::utc_stamp(crate::paths::now_secs()),
    )
    .map_err(io(path))?;
    if mysql {
        writeln!(out, "SET NAMES utf8mb4;\nSET FOREIGN_KEY_CHECKS = 0;\nSET UNIQUE_CHECKS = 0;\n").map_err(io(path))?;
    } else {
        writeln!(out, "PRAGMA foreign_keys = OFF;\nBEGIN;\n").map_err(io(path))?;
    }

    // MySQL generated columns can't be inserted into: leave them out of the INSERTs.
    let generated: Vec<(String, String)> = if mysql && opts.data {
        let sql = format!(
            "SELECT TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = '{}' AND EXTRA LIKE '%GENERATED%'",
            database.replace('\\', "\\\\").replace('\'', "''")
        );
        let rs = read(session, runs, None, sql, 100_000).await.unwrap_or_else(|_| ResultSet::new(vec![], vec![], false));
        rs.select(None, None)
            .rows
            .iter()
            .filter_map(|r| Some((r.first()?.as_deref()?.to_string(), r.get(1)?.as_deref()?.to_string())))
            .collect()
    } else {
        vec![]
    };

    let tables: Vec<_> = objects.iter().filter(|o| o.kind == ObjectKind::Table && wanted(&o.name)).collect();
    let views: Vec<_> =
        if opts.structure { objects.iter().filter(|o| o.kind == ObjectKind::View && wanted(&o.name)).collect() } else { vec![] };
    let count = tables.len() + views.len();
    for (index, t) in tables.iter().enumerate() {
        if hooks.cancel.is_set() {
            return Err(CANCELLED.into());
        }
        if opts.structure {
            let ddl = meta::ddl(session, database, ObjectKind::Table, &t.name).await?;
            let drop = if opts.drop_existing { format!("DROP TABLE IF EXISTS {};\n", q(&t.name)) } else { String::new() };
            writeln!(out, "-- Table {}\n{drop}{}\n", q(&t.name), ddl.trim_end()).map_err(io(path))?;
        } else {
            writeln!(out, "-- Table {}\n", q(&t.name)).map_err(io(path))?;
        }
        stats.tables += 1;
        if !opts.data {
            (hooks.progress)(&ExportProgress { table: t.name.clone(), index, count, rows: 0, done: true });
            continue;
        }
        let rows = each_page(session, runs, database, &t.name, (index, count), hooks, |rs| {
            let cols: Vec<u32> = (0..rs.columns.len())
                .filter(|&c| !generated.iter().any(|(tab, col)| tab == &t.name && col == &rs.columns[c].name))
                .map(|c| c as u32)
                .collect();
            let sel = rs.select(None, Some(&cols));
            if !sel.rows.is_empty() {
                let text = results::insert_statements(rs, &sel, dialect(session), &t.name, opts.rows_per_insert);
                out.write_all(text.as_bytes()).map_err(io(path))?;
            }
            Ok(true)
        })
        .await?;
        stats.rows += rows;
        writeln!(out).map_err(io(path))?;
        (hooks.progress)(&ExportProgress { table: t.name.clone(), index, count, rows, done: true });
    }

    for (i, v) in views.iter().enumerate() {
        let ddl = meta::ddl(session, database, ObjectKind::View, &v.name).await?;
        let drop = if opts.drop_existing { format!("DROP VIEW IF EXISTS {};\n", q(&v.name)) } else { String::new() };
        writeln!(out, "-- View {}\n{drop}{}\n", q(&v.name), ddl.trim_end()).map_err(io(path))?;
        stats.views += 1;
        (hooks.progress)(&ExportProgress { table: v.name.clone(), index: tables.len() + i, count, rows: 0, done: true });
    }

    if mysql && opts.structure && opts.routines {
        // Bodies contain semicolons: DELIMITER blocks, as the mysql client (and `tb query`) read them.
        for kind in [ObjectKind::Function, ObjectKind::Procedure, ObjectKind::Trigger] {
            // Triggers only of the tables in the script (it wouldn't load otherwise).
            let in_script = |o: &&meta::DbObject| kind != ObjectKind::Trigger || o.parent.as_deref().is_none_or(|p| wanted(p));
            for o in objects.iter().filter(|o| o.kind == kind).filter(in_script) {
                let Ok(ddl) = meta::ddl(session, database, kind, &o.name).await else { continue };
                let word = match kind {
                    ObjectKind::Function => "FUNCTION",
                    ObjectKind::Procedure => "PROCEDURE",
                    _ => "TRIGGER",
                };
                let body = ddl.trim_end().trim_end_matches(';');
                let drop = if opts.drop_existing { format!("DROP {word} IF EXISTS {};\n", q(&o.name)) } else { String::new() };
                writeln!(out, "-- {} {}\n{drop}DELIMITER ;;\n{body} ;;\nDELIMITER ;\n", word.to_lowercase(), q(&o.name)).map_err(io(path))?;
                stats.routines += 1;
            }
        }
    } else if !mysql && opts.structure {
        // SQLite keeps indexes and triggers as separate entries.
        let names = tables.iter().map(|o| o.name.clone()).collect::<Vec<_>>();
        let sql = format!("SELECT tbl_name, sql FROM {}.sqlite_master WHERE type IN ('index', 'trigger') AND sql IS NOT NULL", quote_sqlite(database));
        let rs = read(session, runs, None, sql, 100_000).await?;
        for r in rs.select(None, None).rows {
            let (Some(table), Some(sql)) = (r.first().and_then(|c| c.as_deref()), r.get(1).and_then(|c| c.as_deref())) else { continue };
            if names.iter().any(|n| n == table) {
                writeln!(out, "{};\n", sql.trim_end().trim_end_matches(';')).map_err(io(path))?;
                stats.routines += 1;
            }
        }
    }

    if mysql {
        writeln!(out, "SET UNIQUE_CHECKS = 1;\nSET FOREIGN_KEY_CHECKS = 1;").map_err(io(path))?;
    } else {
        writeln!(out, "COMMIT;\nPRAGMA foreign_keys = ON;").map_err(io(path))?;
    }
    out.flush().map_err(io(path))?;
    Ok(stats)
}

/// The formats of the Export dialog. SQL engines: the first seven; MongoDB: the `Mongo*` ones.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ExportFormat {
    /// One SQL script: structure, data or both.
    SqlScript,
    Csv,
    /// A JSON array of row objects per table.
    Json,
    /// One JSON object per line per table.
    JsonLines,
    Markdown,
    /// One workbook, one sheet per table.
    Xlsx,
    /// INSERT statements, one file per table.
    Insert,
    /// An Extended JSON array per collection (`mongoimport --jsonArray`).
    MongoJson,
    /// One Extended JSON document per line per collection (`mongoimport`).
    MongoJsonLines,
    /// CSV with nested fields flattened to dotted names (`address.city`).
    MongoCsv,
    /// One mongosh script of `insertMany` batches.
    MongoShell,
}

impl ExportFormat {
    pub fn mongo(self) -> bool {
        matches!(self, Self::MongoJson | Self::MongoJsonLines | Self::MongoCsv | Self::MongoShell)
    }

    /// Everything goes in one file (otherwise one file per table).
    pub fn one_file(self) -> bool {
        matches!(self, Self::SqlScript | Self::Xlsx | Self::MongoShell)
    }

    fn extension(self) -> &'static str {
        match self {
            Self::SqlScript | Self::Insert => "sql",
            Self::Csv | Self::MongoCsv => "csv",
            Self::Json | Self::MongoJson => "json",
            Self::JsonLines | Self::MongoJsonLines => "jsonl",
            Self::Markdown => "md",
            Self::Xlsx => "xlsx",
            Self::MongoShell => "js",
        }
    }
}

fn yes() -> bool {
    true
}
fn default_batch() -> usize {
    ROWS_PER_INSERT
}
fn comma() -> String {
    ",".into()
}

/// An export from the Export dialog.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOptions {
    pub format: ExportFormat,
    /// Tables, views or collections, in this order.
    pub tables: Vec<String>,
    /// The file (one-file formats, or a single table), otherwise the folder.
    pub path: PathBuf,
    /// SQL script: CREATE statements.
    #[serde(default = "yes")]
    pub structure: bool,
    /// SQL script: the rows.
    #[serde(default = "yes")]
    pub data: bool,
    /// SQL script: DROP … IF EXISTS before each CREATE.
    #[serde(default)]
    pub drop_existing: bool,
    /// SQL script (MySQL): functions, procedures and triggers.
    #[serde(default)]
    pub routines: bool,
    /// Rows per INSERT statement, documents per insertMany.
    #[serde(default = "default_batch")]
    pub batch_size: usize,
    /// CSV: a header line with the column names.
    #[serde(default = "yes")]
    pub header: bool,
    /// CSV: one character, or "\t" for tabs.
    #[serde(default = "comma")]
    pub delimiter: String,
    /// MongoDB JSON: canonical Extended JSON (every type spelled out) instead of relaxed.
    #[serde(default)]
    pub canonical: bool,
}

impl ExportOptions {
    pub fn new(format: ExportFormat, tables: Vec<String>, path: PathBuf) -> Self {
        Self {
            format,
            tables,
            path,
            structure: true,
            data: true,
            drop_existing: false,
            routines: false,
            batch_size: default_batch(),
            header: true,
            delimiter: comma(),
            canonical: false,
        }
    }

    /// The export is one file (`path`), not a folder of files.
    pub fn single_file(&self) -> bool {
        self.format.one_file() || self.tables.len() == 1
    }

    fn delimiter_byte(&self) -> Result<u8, String> {
        match self.delimiter.as_str() {
            "\t" | "\\t" | "tab" => Ok(b'\t'),
            d if d.len() == 1 && d.is_ascii() && d != "\"" && d != "\n" && d != "\r" => Ok(d.as_bytes()[0]),
            _ => Err("The delimiter must be one character (or a tab).".into()),
        }
    }

    fn extension(&self) -> &'static str {
        match self.format {
            ExportFormat::Csv | ExportFormat::MongoCsv if self.delimiter_byte() == Ok(b'\t') => "tsv",
            f => f.extension(),
        }
    }
}

/// A file an export will write.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportTarget {
    /// The table it holds (`None` = every table, in one file).
    pub table: Option<String>,
    pub path: PathBuf,
    /// A file is already there (it will be replaced).
    pub exists: bool,
}

/// The files an export writes: `path` itself, or one file per table in the folder `path`, named
/// after the table (made safe for Windows, and unique even ignoring case).
pub fn targets(opts: &ExportOptions) -> Vec<ExportTarget> {
    if opts.single_file() {
        let table = if opts.format.one_file() { None } else { opts.tables.first().cloned() };
        return vec![ExportTarget { table, exists: opts.path.is_file(), path: opts.path.clone() }];
    }
    let ext = opts.extension();
    let mut taken: Vec<String> = Vec::new();
    opts.tables
        .iter()
        .map(|t| {
            let base = safe_file_name(t);
            let mut name = format!("{base}.{ext}");
            let mut n = 2;
            while taken.contains(&name.to_lowercase()) {
                name = format!("{base} ({n}).{ext}");
                n += 1;
            }
            taken.push(name.to_lowercase());
            let path = opts.path.join(&name);
            ExportTarget { table: Some(t.clone()), exists: path.is_file(), path }
        })
        .collect()
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedFile {
    pub table: Option<String>,
    pub path: PathBuf,
    pub rows: u64,
    /// Not every row fitted (an Excel sheet holds 1,048,575 rows).
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSummary {
    /// The file written, or the folder holding the files.
    pub path: PathBuf,
    pub folder: bool,
    pub files: Vec<ExportedFile>,
    pub tables: usize,
    pub rows: u64,
    /// Things worth knowing (rows left out, long text cut).
    pub notes: Vec<String>,
}

/// Files are written next to their final name with `.tbpart` added and renamed when the whole
/// export has succeeded; a failed or cancelled export removes them and leaves existing files
/// untouched.
#[derive(Default)]
struct Parts(Vec<(PathBuf, PathBuf)>);

impl Parts {
    fn path(&mut self, target: &Path) -> PathBuf {
        let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let part = target.with_file_name(format!("{name}.tbpart"));
        self.0.push((part.clone(), target.to_path_buf()));
        part
    }

    fn create(&mut self, target: &Path) -> Result<std::io::BufWriter<std::fs::File>, String> {
        let part = self.path(target);
        let file = std::fs::File::create(&part).map_err(io(target))?;
        Ok(std::io::BufWriter::with_capacity(256 * 1024, file))
    }

    fn commit(&self) -> Result<(), String> {
        for (part, target) in &self.0 {
            std::fs::rename(part, target).map_err(io(target))?;
        }
        Ok(())
    }

    fn discard(&self) {
        for (part, _) in &self.0 {
            let _ = std::fs::remove_file(part);
        }
    }
}

/// Export tables, views or collections from the Export dialog: streamed page by page, with
/// progress, stoppable with `hooks.cancel` (then returns `CANCELLED`).
pub async fn export(session: &SessionHandle, runs: &Runs, database: &str, opts: &ExportOptions, hooks: &Hooks<'_>) -> Result<ExportSummary, String> {
    let mongo = matches!(session.backend, Backend::Mongo(_));
    if opts.format.mongo() != mongo {
        return Err("That format isn't available for this connection.".into());
    }
    if opts.tables.is_empty() {
        return Err("Choose at least one table to export.".into());
    }
    if opts.format == ExportFormat::SqlScript && !opts.structure && !opts.data {
        return Err("Choose structure, data or both.".into());
    }
    opts.delimiter_byte()?;
    let objects = meta::objects(session, database, false).await?;
    if let Some(missing) =
        opts.tables.iter().find(|t| !objects.iter().any(|o| &o.name == *t && matches!(o.kind, ObjectKind::Table | ObjectKind::View)))
    {
        return Err(format!("There's no table or view \"{missing}\" in {database}."));
    }
    if opts.single_file() {
        if opts.path.is_dir() {
            return Err(format!("{} is a folder; choose a file name.", opts.path.display()));
        }
    } else {
        if opts.path.is_file() {
            return Err(format!("{} is a file; choose a folder for one file per table.", opts.path.display()));
        }
        std::fs::create_dir_all(&opts.path).map_err(io(&opts.path))?;
    }

    let mut parts = Parts::default();
    let result = match opts.format {
        ExportFormat::SqlScript => export_script(session, runs, database, opts, hooks, &mut parts).await,
        ExportFormat::Xlsx => export_xlsx(session, runs, database, opts, hooks, &mut parts).await,
        f if f.mongo() => export_mongo(session, database, opts, hooks, &mut parts).await,
        _ => export_rows(session, runs, database, opts, hooks, &mut parts).await,
    };
    let result = result.and_then(|s| parts.commit().map(|_| s));
    if result.is_err() {
        parts.discard();
    }
    result
}

fn summary(opts: &ExportOptions, files: Vec<ExportedFile>, notes: Vec<String>) -> ExportSummary {
    ExportSummary {
        path: opts.path.clone(),
        folder: !opts.single_file(),
        rows: files.iter().map(|f| f.rows).sum(),
        tables: opts.tables.len(),
        files,
        notes,
    }
}

async fn export_script(
    session: &SessionHandle,
    runs: &Runs,
    database: &str,
    opts: &ExportOptions,
    hooks: &Hooks<'_>,
    parts: &mut Parts,
) -> Result<ExportSummary, String> {
    let part = parts.path(&opts.path);
    let script = ScriptOptions {
        tables: Some(opts.tables.clone()),
        structure: opts.structure,
        data: opts.data,
        drop_existing: opts.drop_existing,
        rows_per_insert: opts.batch_size.max(1),
        routines: opts.routines,
    };
    let stats = script_sql(session, runs, database, &part, &script, hooks).await?;
    let file = ExportedFile { table: None, path: opts.path.clone(), rows: stats.rows, truncated: false };
    Ok(summary(opts, vec![file], vec![]))
}

/// CSV, JSON, JSON Lines, Markdown or INSERTs: one file per table or view.
async fn export_rows(
    session: &SessionHandle,
    runs: &Runs,
    database: &str,
    opts: &ExportOptions,
    hooks: &Hooks<'_>,
    parts: &mut Parts,
) -> Result<ExportSummary, String> {
    let list = targets(opts);
    let count = list.len();
    let mut files = Vec::with_capacity(count);
    for (index, target) in list.into_iter().enumerate() {
        let table = target.table.clone().unwrap_or_default();
        let format = match opts.format {
            ExportFormat::Csv => results::RowFormat::Csv { delimiter: opts.delimiter_byte()?, header: opts.header },
            ExportFormat::Json => results::RowFormat::Json,
            ExportFormat::JsonLines => results::RowFormat::JsonLines,
            ExportFormat::Markdown => results::RowFormat::Markdown,
            _ => results::RowFormat::Insert { dialect: dialect(session), table: table.clone(), rows_per_statement: opts.batch_size.max(1) },
        };
        let path = target.path.clone();
        let mut writer = results::RowWriter::new(parts.create(&path)?, format);
        each_page(session, runs, database, &table, (index, count), hooks, |rs| {
            writer.page(rs, None).map_err(io(&path))?;
            Ok(true)
        })
        .await?;
        let rows = writer.rows();
        writer.finish().map_err(io(&path))?;
        (hooks.progress)(&ExportProgress { table: table.clone(), index, count, rows, done: true });
        files.push(ExportedFile { table: target.table, path, rows, truncated: false });
    }
    Ok(summary(opts, files, vec![]))
}

/// An Excel sheet name: at most 31 characters, none of `[]:*?/\`, unique ignoring case.
fn sheet_name(table: &str, taken: &mut Vec<String>) -> String {
    let clean: String = table.chars().map(|c| if "[]:*?/\\".contains(c) { '_' } else { c }).collect();
    let clean = clean.trim_matches('\'').to_string();
    let clean = if clean.is_empty() { "Sheet".to_string() } else { clean };
    let mut n = 1;
    loop {
        let suffix = if n == 1 { String::new() } else { format!(" ({n})") };
        let name: String = clean.chars().take(31 - suffix.chars().count()).collect::<String>() + &suffix;
        if !taken.contains(&name.to_lowercase()) {
            taken.push(name.to_lowercase());
            return name;
        }
        n += 1;
    }
}

/// One workbook with a sheet per table. The workbook is built in memory and saved at the end.
async fn export_xlsx(
    session: &SessionHandle,
    runs: &Runs,
    database: &str,
    opts: &ExportOptions,
    hooks: &Hooks<'_>,
    parts: &mut Parts,
) -> Result<ExportSummary, String> {
    let count = opts.tables.len();
    let mut sheets = Vec::with_capacity(count);
    let mut taken = Vec::new();
    let mut notes = Vec::new();
    let mut files = Vec::new();
    for (index, table) in opts.tables.iter().enumerate() {
        let mut sheet = rust_xlsxwriter::Worksheet::new();
        sheet.set_name(sheet_name(table, &mut taken)).map_err(|e| e.to_string())?;
        let (mut written, mut cut, mut first) = (0usize, false, true);
        let mut failed = None;
        let read = each_page(session, runs, database, table, (index, count), hooks, |rs| {
            if first {
                results::xlsx_header(&mut sheet, rs)?;
                first = false;
            }
            let room = results::XLSX_MAX_ROWS - written;
            match results::xlsx_rows(&mut sheet, rs, 1 + written as u32, room) {
                Ok((n, c)) => {
                    written += n;
                    cut |= c;
                }
                Err(e) => failed = Some(e),
            }
            Ok(failed.is_none() && written < results::XLSX_MAX_ROWS)
        })
        .await?;
        if let Some(e) = failed {
            return Err(format!("Writing {table}: {e}"));
        }
        // A full sheet stops reading; there may be more rows than were read.
        let truncated = written >= results::XLSX_MAX_ROWS && read > written as u64;
        if truncated {
            notes.push(format!("{table}: only the first {} rows fit in an Excel sheet.", results::XLSX_MAX_ROWS));
        }
        if cut {
            notes.push(format!("{table}: text longer than 32,767 characters was cut to fit Excel cells."));
        }
        (hooks.progress)(&ExportProgress { table: table.clone(), index, count, rows: written as u64, done: true });
        files.push(ExportedFile { table: Some(table.clone()), path: opts.path.clone(), rows: written as u64, truncated });
        sheets.push(sheet);
    }
    let mut workbook = rust_xlsxwriter::Workbook::new();
    for sheet in sheets {
        workbook.push_worksheet(sheet);
    }
    let part = parts.path(&opts.path);
    workbook.save(&part).map_err(|e| format!("Could not write {}: {e}", opts.path.display()))?;
    Ok(summary(opts, files, notes))
}

// ---------- MongoDB exports ----------

/// Every document of a collection (or view) straight from a cursor, so memory stays small.
async fn each_document(
    db: &mongodb::Database,
    name: &str,
    (index, count): (usize, usize),
    hooks: &Hooks<'_>,
    mut each: impl FnMut(&mongodb::bson::Document) -> Result<(), String>,
) -> Result<u64, String> {
    use futures_util::TryStreamExt;
    let coll = db.collection::<mongodb::bson::Document>(name);
    let mut cursor = coll.find(mongodb::bson::doc! {}).await.map_err(|e| format!("Reading {name}: {e}"))?;
    let mut n = 0u64;
    loop {
        if hooks.cancel.is_set() {
            return Err(CANCELLED.into());
        }
        let next = tokio::select! {
            d = cursor.try_next() => d,
            _ = hooks.cancel.wake.notified() => return Err(CANCELLED.into()),
        };
        let Some(d) = next.map_err(|e| format!("Reading {name}: {e}"))? else { break };
        each(&d)?;
        n += 1;
        if n % 1000 == 0 {
            (hooks.progress)(&ExportProgress { table: name.to_string(), index, count, rows: n, done: false });
        }
    }
    (hooks.progress)(&ExportProgress { table: name.to_string(), index, count, rows: n, done: true });
    Ok(n)
}

/// Nested documents as dotted field names (`address.city`); arrays stay one value.
pub fn flatten<'a>(d: &'a mongodb::bson::Document, prefix: &str, out: &mut Vec<(String, &'a mongodb::bson::Bson)>) {
    for (k, v) in d {
        let key = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        match v {
            mongodb::bson::Bson::Document(inner) if !inner.is_empty() => flatten(inner, &key, out),
            _ => out.push((key, v)),
        }
    }
}

/// A value in a CSV cell: ObjectIds as their hex, dates as ISO 8601, arrays and documents as
/// relaxed Extended JSON; null as an empty cell.
pub fn csv_text(v: &mongodb::bson::Bson) -> String {
    match v {
        mongodb::bson::Bson::ObjectId(o) => o.to_hex(),
        other => super::mongo::display(other).map(String::from).unwrap_or_default(),
    }
}

/// One `insertMany` statement for mongosh (documents already in mongosh syntax).
pub fn shell_insert(collection: &str, docs: &[String]) -> String {
    let body: Vec<String> = docs.iter().map(|d| format!("  {d}")).collect();
    format!("db.getCollection({}).insertMany([\n{}\n]);\n", serde_json::to_string(collection).unwrap_or_default(), body.join(",\n"))
}

/// Documents sampled to find a collection's CSV columns.
const CSV_SAMPLE: i64 = 1000;

async fn export_mongo(session: &SessionHandle, database: &str, opts: &ExportOptions, hooks: &Hooks<'_>, parts: &mut Parts) -> Result<ExportSummary, String> {
    use futures_util::TryStreamExt;
    let Backend::Mongo(b) = &session.backend else { return Err("Not a MongoDB connection.".into()) };
    let db = b.client.database(database);
    let count = opts.tables.len();
    let batch = opts.batch_size.max(1);
    let mut files = Vec::new();
    let mut notes = Vec::new();

    if opts.format == ExportFormat::MongoShell {
        let mut out = parts.create(&opts.path)?;
        let path = opts.path.clone();
        writeln!(
            out,
            "// Tableboat export of {} ({} {}), {}\n// Run it in mongosh while using the target database (paste it, or: mongosh <url> {}).\n",
            database,
            session.info.product,
            session.info.version,
            crate::paths::utc_stamp(crate::paths::now_secs()),
            path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        )
        .map_err(io(&path))?;
        for (index, name) in opts.tables.iter().enumerate() {
            writeln!(out, "// Collection {}", serde_json::to_string(name).unwrap_or_default()).map_err(io(&path))?;
            let mut pending: Vec<String> = Vec::with_capacity(batch);
            let n = each_document(&db, name, (index, count), hooks, |d| {
                pending.push(super::mongo_doc::shell_doc(d, false));
                if pending.len() >= batch {
                    out.write_all(shell_insert(name, &pending).as_bytes()).map_err(io(&path))?;
                    pending.clear();
                }
                Ok(())
            })
            .await?;
            if !pending.is_empty() {
                out.write_all(shell_insert(name, &pending).as_bytes()).map_err(io(&path))?;
            }
            if n == 0 {
                writeln!(out, "// (no documents)").map_err(io(&path))?;
            }
            writeln!(out).map_err(io(&path))?;
            files.push(ExportedFile { table: Some(name.clone()), path: path.clone(), rows: n, truncated: false });
        }
        out.flush().map_err(io(&path))?;
        return Ok(summary(opts, files, notes));
    }

    let list = targets(opts);
    for (index, target) in list.into_iter().enumerate() {
        let name = target.table.clone().unwrap_or_default();
        let path = target.path.clone();
        let mut out = parts.create(&path)?;
        let n = match opts.format {
            ExportFormat::MongoJson => {
                out.write_all(b"[").map_err(io(&path))?;
                let mut n = 0u64;
                each_document(&db, &name, (index, count), hooks, |d| {
                    let v = if opts.canonical {
                        mongodb::bson::Bson::Document(d.clone()).into_canonical_extjson()
                    } else {
                        mongodb::bson::Bson::Document(d.clone()).into_relaxed_extjson()
                    };
                    let text = serde_json::to_string_pretty(&v).unwrap_or_default();
                    let indented = text.lines().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n");
                    write!(out, "{}{indented}", if n == 0 { "\n" } else { ",\n" }).map_err(io(&path))?;
                    n += 1;
                    Ok(())
                })
                .await?;
                out.write_all(if n == 0 { b"]\n" as &[u8] } else { b"\n]\n" }).map_err(io(&path))?;
                n
            }
            ExportFormat::MongoJsonLines => {
                each_document(&db, &name, (index, count), hooks, |d| {
                    let line = if opts.canonical { super::mongo_doc::canonical_json(d) } else { super::mongo_doc::relaxed_json(d, false) };
                    writeln!(out, "{line}").map_err(io(&path))
                })
                .await?
            }
            _ => {
                // Columns: every field of the first documents, `_id` first.
                let coll = db.collection::<mongodb::bson::Document>(&name);
                let mut fields: Vec<String> = vec!["_id".into()];
                let mut sample = coll.find(mongodb::bson::doc! {}).limit(CSV_SAMPLE).await.map_err(|e| format!("Reading {name}: {e}"))?;
                while let Some(d) = sample.try_next().await.map_err(|e| format!("Reading {name}: {e}"))? {
                    let mut flat = Vec::new();
                    flatten(&d, "", &mut flat);
                    for (k, _) in flat {
                        if !fields.contains(&k) {
                            fields.push(k);
                        }
                    }
                }
                drop(sample);
                let delimiter = opts.delimiter_byte()?;
                let csv_err = |e: csv::Error| format!("Could not write {}: {e}", path.display());
                out.write_all("\u{feff}".as_bytes()).map_err(io(&path))?;
                let mut w = csv::WriterBuilder::new()
                    .delimiter(delimiter)
                    .terminator(csv::Terminator::CRLF)
                    .quote_style(csv::QuoteStyle::Necessary)
                    .from_writer(&mut out);
                if opts.header {
                    w.write_record(&fields).map_err(csv_err)?;
                }
                let mut extra = false;
                let n = each_document(&db, &name, (index, count), hooks, |d| {
                    let mut flat = Vec::new();
                    flatten(d, "", &mut flat);
                    extra |= flat.iter().any(|(k, _)| !fields.contains(k));
                    let row = fields.iter().map(|f| flat.iter().find(|(k, _)| k == f).map(|(_, v)| csv_text(v)).unwrap_or_default());
                    w.write_record(row).map_err(csv_err)
                })
                .await?;
                w.flush().map_err(io(&path))?;
                drop(w);
                if extra {
                    notes.push(format!(
                        "{name}: some documents have fields that weren't in the first {CSV_SAMPLE}; those fields were left out of the CSV."
                    ));
                }
                n
            }
        };
        out.flush().map_err(io(&path))?;
        files.push(ExportedFile { table: Some(name), path, rows: n, truncated: false });
    }
    Ok(summary(opts, files, notes))
}

/// A file name that Windows accepts for a collection name.
fn safe_file_name(name: &str) -> String {
    let s: String = name.chars().map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '_' } else { c }).collect();
    if s.trim_matches('.').is_empty() { "_".into() } else { s }
}

/// One file per collection, one document per line in canonical Extended JSON (`mongoexport
/// --jsonFormat=canonical`; `mongoimport` reads it): every type and all nesting kept exactly.
/// Read straight from a cursor, so memory stays small.
async fn dump_mongo(session: &SessionHandle, _runs: &Runs, database: &str, folder: &Path, opts: &DumpOptions) -> Result<DumpStats, String> {
    use futures_util::TryStreamExt;
    let Backend::Mongo(b) = &session.backend else { return Err("Not a MongoDB connection.".into()) };
    let objects = meta::objects(session, database, true).await?;
    let collections: Vec<_> = objects.iter().filter(|o| o.kind == ObjectKind::Table && wanted(opts, &o.name)).collect();
    if let Some(list) = &opts.tables {
        if let Some(missing) = list.iter().find(|t| !collections.iter().any(|o| &o.name == *t)) {
            return Err(format!("There's no collection \"{missing}\" in {database}."));
        }
    }
    if folder.is_file() {
        return Err(format!("{} is a file; MongoDB databases are exported to a folder (one JSON file per collection).", folder.display()));
    }
    std::fs::create_dir_all(folder).map_err(io(folder))?;
    let db = b.client.database(database);
    let mut stats = DumpStats { path: folder.to_path_buf(), collections: true, ..Default::default() };
    for c in collections {
        let path = folder.join(format!("{}.json", safe_file_name(&c.name)));
        let file = std::fs::File::create(&path).map_err(io(&path))?;
        let mut out = std::io::BufWriter::new(file);
        if opts.data {
            let coll = db.collection::<mongodb::bson::Document>(&c.name);
            let mut cursor = coll.find(mongodb::bson::doc! {}).await.map_err(|e| format!("Reading {}: {e}", c.name))?;
            while let Some(d) = cursor.try_next().await.map_err(|e| format!("Reading {}: {e}", c.name))? {
                writeln!(out, "{}", super::mongo_doc::canonical_json(&d)).map_err(io(&path))?;
                stats.rows += 1;
            }
        }
        out.flush().map_err(io(&path))?;
        stats.tables += 1;
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conn::model::{Connection, Engine};
    use std::sync::Arc;

    /// A throwaway SQLite file with a few awkward values, opened as a session.
    fn sqlite_session(dir: &Path) -> SessionHandle {
        let file = dir.join("source.sqlite");
        let db = rusqlite::Connection::open(&file).unwrap();
        db.execute_batch(
            "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT, note TEXT, score REAL, big INTEGER, photo BLOB);
             CREATE INDEX people_name ON people(name);
             INSERT INTO people VALUES (1, 'O''Brien', 'line one
line two', 1.5, 9223372036854775807, X'00FF10');
             INSERT INTO people VALUES (2, 'Zoë \"quoted\", comma', NULL, -0.25, -42, NULL);
             INSERT INTO people VALUES (3, 'back\\slash', '', NULL, 0, X'');
             CREATE TABLE \"odd name\" (k TEXT, v TEXT);
             INSERT INTO \"odd name\" VALUES ('a', 'b');
             CREATE VIEW grown AS SELECT id, name FROM people WHERE id > 1;",
        )
        .unwrap();
        drop(db);
        let connection = Connection { engine: Engine::Sqlite, file: Some(file.display().to_string()), ..Default::default() };
        let (b, info) = super::super::sqlite::SqliteBackend::open(&connection).unwrap();
        SessionHandle { connection, info, backend: Backend::Sqlite(Arc::new(b)), meta: Arc::new(tokio::sync::Mutex::new(Default::default())) }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tableboat-export-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The dump as written (without its time-stamped first line).
    fn without_stamp(text: &str) -> String {
        text.lines().skip(1).collect::<Vec<_>>().join("\n")
    }

    #[tokio::test]
    async fn dump_output_golden() {
        let dir = temp_dir("golden");
        let session = sqlite_session(&dir);
        let runs = Runs::default();
        let out = dir.join("dump.sql");
        dump(&session, &runs, "main", &out, &DumpOptions { tables: None, data: true }).await.unwrap();
        let text = without_stamp(&std::fs::read_to_string(&out).unwrap());
        // TABLEBOAT_EXPORT_GOLDEN=<file>: the first run writes it, later runs compare.
        if let Ok(golden) = std::env::var("TABLEBOAT_EXPORT_GOLDEN") {
            if std::path::Path::new(&golden).exists() {
                assert_eq!(text, std::fs::read_to_string(&golden).unwrap());
            } else {
                std::fs::write(&golden, &text).unwrap();
            }
        }
        assert!(text.contains("DROP TABLE IF EXISTS \"people\";\nCREATE TABLE people"), "{text}");
        assert!(text.contains("CREATE INDEX people_name ON people(name);"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn all_rows(db: &rusqlite::Connection, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
        let mut stmt = db.prepare(sql).unwrap();
        let n = stmt.column_count();
        stmt.query_map([], |r| (0..n).map(|i| r.get::<_, rusqlite::types::Value>(i)).collect()).unwrap().map(Result::unwrap).collect()
    }

    fn hooks_none(cancel: &Cancel) -> Hooks<'_> {
        Hooks { cancel, progress: &|_| {} }
    }

    #[tokio::test]
    async fn sql_script_round_trip() {
        let dir = temp_dir("script");
        let session = sqlite_session(&dir);
        let runs = Runs::default();
        let cancel = Cancel::default();
        let path = dir.join("out.sql");
        let mut opts = ExportOptions::new(ExportFormat::SqlScript, vec!["people".into(), "odd name".into(), "grown".into()], path.clone());
        opts.drop_existing = true;
        opts.batch_size = 2;
        let seen = std::sync::Mutex::new(Vec::new());
        let progress = |p: &ExportProgress| seen.lock().unwrap().push((p.table.clone(), p.rows, p.done));
        let summary = export(&session, &runs, "main", &opts, &Hooks { cancel: &cancel, progress: &progress }).await.unwrap();
        assert_eq!(summary.rows, 4);
        assert!(!summary.folder);
        assert!(seen.lock().unwrap().contains(&("people".to_string(), 3, true)));
        let script = std::fs::read_to_string(&path).unwrap();
        assert!(!dir.join("out.sql.tbpart").exists());

        // Load it into a new database and compare.
        let copy = rusqlite::Connection::open(dir.join("copy.sqlite")).unwrap();
        copy.execute_batch(&script).unwrap();
        let src = rusqlite::Connection::open(dir.join("source.sqlite")).unwrap();
        for sql in ["SELECT * FROM people ORDER BY id", "SELECT * FROM \"odd name\"", "SELECT * FROM grown ORDER BY id"] {
            assert_eq!(all_rows(&src, sql), all_rows(&copy, sql), "{sql}");
        }
        let blob: Vec<u8> = copy.query_row("SELECT photo FROM people WHERE id = 1", [], |r| r.get(0)).unwrap();
        assert_eq!(blob, vec![0x00, 0xFF, 0x10]);

        // Data only: no CREATE, loads into the existing tables.
        let mut data_only = opts.clone();
        data_only.structure = false;
        data_only.tables = vec!["people".into()];
        export(&session, &runs, "main", &data_only, &hooks_none(&cancel)).await.unwrap();
        let script = std::fs::read_to_string(&path).unwrap();
        assert!(!script.contains("CREATE"), "{script}");
        copy.execute_batch("DELETE FROM people").unwrap();
        copy.execute_batch(&script).unwrap();
        assert_eq!(all_rows(&src, "SELECT * FROM people ORDER BY id"), all_rows(&copy, "SELECT * FROM people ORDER BY id"));
        drop((copy, src));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn csv_json_lines_and_friends() {
        let dir = temp_dir("rows");
        let session = sqlite_session(&dir);
        let runs = Runs::default();
        let cancel = Cancel::default();
        let folder = dir.join("out");

        // Several tables: one file each, in a folder.
        let opts = ExportOptions::new(ExportFormat::Csv, vec!["people".into(), "odd name".into(), "grown".into()], folder.clone());
        let summary = export(&session, &runs, "main", &opts, &hooks_none(&cancel)).await.unwrap();
        assert!(summary.folder);
        assert_eq!(summary.files.len(), 3);
        assert_eq!(summary.rows, 3 + 1 + 2);
        let csv = std::fs::read_to_string(folder.join("people.csv")).unwrap();
        let expected = "\u{feff}id,name,note,score,big,photo\r\n\
            1,O'Brien,\"line one\nline two\",1.5,9223372036854775807,0x00FF10\r\n\
            2,\"Zoë \"\"quoted\"\", comma\",,-0.25,-42,\r\n\
            3,back\\slash,,,0,0x\r\n";
        assert_eq!(csv, expected);
        assert_eq!(std::fs::read_to_string(folder.join("grown.csv")).unwrap().lines().count(), 3, "a view's rows");

        // Tabs, no header: .tsv.
        let mut tsv = opts.clone();
        tsv.delimiter = "\t".into();
        tsv.header = false;
        tsv.tables = vec!["odd name".into(), "people".into()];
        export(&session, &runs, "main", &tsv, &hooks_none(&cancel)).await.unwrap();
        assert_eq!(std::fs::read_to_string(folder.join("odd name.tsv")).unwrap(), "\u{feff}a\tb\r\n");

        // JSON Lines: one object per line, numbers exact, NULL as null.
        let file = dir.join("people.jsonl");
        let jl = ExportOptions::new(ExportFormat::JsonLines, vec!["people".into()], file.clone());
        export(&session, &runs, "main", &jl, &hooks_none(&cancel)).await.unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1], r#"{"id":2,"name":"Zoë \"quoted\", comma","note":null,"score":-0.25,"big":-42,"photo":null}"#);
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["note"], "line one\nline two");
        assert!(lines[0].contains("\"big\":9223372036854775807"));

        // JSON array, Markdown and INSERTs.
        let file = dir.join("people.json");
        let opts = ExportOptions::new(ExportFormat::Json, vec!["people".into()], file.clone());
        export(&session, &runs, "main", &opts, &hooks_none(&cancel)).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 3);
        assert_eq!(v[2]["name"], "back\\slash");
        let file = dir.join("people.md");
        let opts = ExportOptions::new(ExportFormat::Markdown, vec!["people".into()], file.clone());
        export(&session, &runs, "main", &opts, &hooks_none(&cancel)).await.unwrap();
        let md = std::fs::read_to_string(&file).unwrap();
        assert!(md.starts_with("| id | name | note | score | big | photo |\n| ---: |"), "{md}");
        assert!(md.contains("line one<br>line two"));
        let file = dir.join("people.sql");
        let mut ins = ExportOptions::new(ExportFormat::Insert, vec!["people".into()], file.clone());
        ins.batch_size = 1;
        export(&session, &runs, "main", &ins, &hooks_none(&cancel)).await.unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap().matches("INSERT INTO \"people\"").count(), 3);

        // Excel: one workbook, a sheet per table.
        let file = dir.join("book.xlsx");
        let xl = ExportOptions::new(ExportFormat::Xlsx, vec!["people".into(), "grown".into()], file.clone());
        let summary = export(&session, &runs, "main", &xl, &hooks_none(&cancel)).await.unwrap();
        assert_eq!(summary.rows, 5);
        assert!(std::fs::metadata(&file).unwrap().len() > 1000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancelled_export_leaves_nothing() {
        let dir = temp_dir("cancel");
        let session = sqlite_session(&dir);
        let runs = Runs::default();
        let cancel = Cancel::default();
        let folder = dir.join("out");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("people.csv"), "keep me").unwrap();
        cancel.cancel(&runs).await;
        let opts = ExportOptions::new(ExportFormat::Csv, vec!["odd name".into(), "people".into()], folder.clone());
        let err = export(&session, &runs, "main", &opts, &hooks_none(&cancel)).await.unwrap_err();
        assert_eq!(err, CANCELLED);
        assert_eq!(std::fs::read_to_string(folder.join("people.csv")).unwrap(), "keep me", "existing file untouched");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1, "no partial files");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_and_sheet_names() {
        let opts = ExportOptions::new(ExportFormat::JsonLines, vec!["Users".into(), "users".into(), "a/b".into()], PathBuf::from("out"));
        let names: Vec<_> = targets(&opts).iter().map(|t| t.path.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec!["Users.jsonl", "users (2).jsonl", "a_b.jsonl"]);
        let one = ExportOptions::new(ExportFormat::Xlsx, vec!["a".into(), "b".into()], PathBuf::from("book.xlsx"));
        assert_eq!(targets(&one).len(), 1);
        let mut taken = Vec::new();
        assert_eq!(sheet_name("orders", &mut taken), "orders");
        assert_eq!(sheet_name("ORDERS", &mut taken), "ORDERS (2)");
        assert_eq!(sheet_name("a[b]:c", &mut taken), "a_b__c");
        assert_eq!(sheet_name(&"x".repeat(40), &mut taken).chars().count(), 31);
    }

    #[test]
    fn mongo_csv_and_shell_text() {
        use mongodb::bson::{doc, oid::ObjectId};
        let id = ObjectId::parse_str("65a1b2c3d4e5f60718293a4b").unwrap();
        let d = doc! { "_id": id, "name": "Ann", "address": { "city": "Pune", "geo": { "lat": 18.5 } }, "tags": ["a", "b"], "empty": {}, "gone": null };
        let mut flat = Vec::new();
        flatten(&d, "", &mut flat);
        let keys: Vec<_> = flat.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["_id", "name", "address.city", "address.geo.lat", "tags", "empty", "gone"]);
        let text: Vec<_> = flat.iter().map(|(_, v)| csv_text(v)).collect();
        assert_eq!(text[0], "65a1b2c3d4e5f60718293a4b");
        assert_eq!(text[2], "Pune");
        assert_eq!(text[4], r#"["a","b"]"#);
        assert_eq!(text[6], "");
        let docs = vec![super::super::mongo_doc::shell_doc(&d, false), "{ x: 1 }".to_string()];
        let s = shell_insert("my \"coll\"", &docs);
        assert!(s.starts_with("db.getCollection(\"my \\\"coll\\\"\").insertMany([\n  { _id: ObjectId("), "{s}");
        assert!(s.ends_with(",\n  { x: 1 }\n]);\n"), "{s}");
    }

    fn big_session(dir: &Path) -> SessionHandle {
        let file = dir.join("big.sqlite");
        let db = rusqlite::Connection::open(&file).unwrap();
        db.execute_batch(
            "CREATE TABLE big (id INTEGER PRIMARY KEY, label TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 12000)
             INSERT INTO big SELECT i, 'row ' || i FROM n;
             CREATE TABLE exact (id INTEGER PRIMARY KEY);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000)
             INSERT INTO exact SELECT i FROM n;
             CREATE TABLE long (t TEXT);
             INSERT INTO long VALUES (substr(hex(zeroblob(20000)), 1, 40000));",
        )
        .unwrap();
        drop(db);
        let connection = Connection { engine: Engine::Sqlite, file: Some(file.display().to_string()), ..Default::default() };
        let (b, info) = super::super::sqlite::SqliteBackend::open(&connection).unwrap();
        SessionHandle { connection, info, backend: Backend::Sqlite(Arc::new(b)), meta: Arc::new(tokio::sync::Mutex::new(Default::default())) }
    }

    #[tokio::test]
    async fn pages_stitch_together() {
        let dir = temp_dir("pages");
        let session = big_session(&dir);
        let runs = Runs::default();
        let cancel = Cancel::default();
        let both = vec!["big".to_string(), "exact".to_string()];

        let folder = dir.join("csv");
        let seen = std::sync::Mutex::new(Vec::new());
        let progress = |p: &ExportProgress| seen.lock().unwrap().push((p.table.clone(), p.rows, p.done));
        let opts = ExportOptions::new(ExportFormat::Csv, both.clone(), folder.clone());
        export(&session, &runs, "main", &opts, &Hooks { cancel: &cancel, progress: &progress }).await.unwrap();
        let csv = std::fs::read_to_string(folder.join("big.csv")).unwrap();
        assert_eq!(csv.matches('\u{feff}').count(), 1);
        assert_eq!(csv.matches("id,label").count(), 1);
        assert_eq!(csv.lines().count(), 12_001);
        assert!(csv.ends_with("12000,row 12000\r\n"));
        assert_eq!(std::fs::read_to_string(folder.join("exact.csv")).unwrap().lines().count(), 5_001);
        let seen = seen.into_inner().unwrap();
        assert!(seen.contains(&("big".to_string(), 5000, false)), "progress between pages");
        assert!(seen.contains(&("big".to_string(), 12000, true)));

        let folder = dir.join("json");
        export(&session, &runs, "main", &ExportOptions::new(ExportFormat::Json, both.clone(), folder.clone()), &hooks_none(&cancel)).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(folder.join("big.json")).unwrap()).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 12_000);
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(folder.join("exact.json")).unwrap()).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 5_000);
        export(&session, &runs, "main", &ExportOptions::new(ExportFormat::JsonLines, both.clone(), folder.clone()), &hooks_none(&cancel)).await.unwrap();
        assert_eq!(std::fs::read_to_string(folder.join("big.jsonl")).unwrap().lines().count(), 12_000);

        let path = dir.join("big.sql");
        let mut script = ExportOptions::new(ExportFormat::SqlScript, both.clone(), path.clone());
        script.batch_size = 333;
        let summary = export(&session, &runs, "main", &script, &hooks_none(&cancel)).await.unwrap();
        assert_eq!(summary.rows, 17_000);
        let copy = rusqlite::Connection::open(dir.join("copy.sqlite")).unwrap();
        copy.execute_batch(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let n: i64 = copy.query_row("SELECT count(*) + sum(id) FROM big", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 12_000 + 12_000 * 12_001 / 2);
        let n: i64 = copy.query_row("SELECT count(*) FROM exact", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 5_000);
        drop(copy);

        // Excel: several pages into one sheet, and a value too long for a cell.
        let file = dir.join("book.xlsx");
        let xl = ExportOptions::new(ExportFormat::Xlsx, vec!["big".into(), "long".into()], file.clone());
        let summary = export(&session, &runs, "main", &xl, &hooks_none(&cancel)).await.unwrap();
        assert_eq!(summary.rows, 12_001);
        assert!(summary.notes.iter().any(|n| n.starts_with("long: text longer")), "{:?}", summary.notes);
        assert!(summary.files.iter().all(|f| !f.truncated));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn options_from_the_dialog() {
        // What ExportDialog.tsx sends.
        let json = r#"{"format":"csv","tables":["a","b"],"path":"C:\\out","structure":true,"data":false,"dropExisting":true,
            "routines":false,"batchSize":50,"header":false,"delimiter":"\t","canonical":true}"#;
        let opts: ExportOptions = serde_json::from_str(json).unwrap();
        assert_eq!(opts.format, ExportFormat::Csv);
        assert!(opts.drop_existing && !opts.data && !opts.header && opts.canonical);
        assert_eq!(opts.batch_size, 50);
        assert_eq!(opts.delimiter_byte(), Ok(b'\t'));
        assert_eq!(targets(&opts)[0].path, PathBuf::from(r"C:\out").join("a.tsv"));
        let mongo: ExportOptions = serde_json::from_str(r#"{"format":"mongo-json-lines","tables":["c"],"path":"c.jsonl"}"#).unwrap();
        assert!(mongo.format.mongo() && mongo.single_file());
    }
}
