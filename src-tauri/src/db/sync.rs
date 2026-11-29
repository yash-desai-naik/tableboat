//! Sync tables between two connections: plan (diff by primary key, dry run) and apply.
//! The rules are in docs/SYNC.md.
//!
//! After a sync each destination table equals its source table: rows missing in the destination
//! are inserted, rows that differ are updated and rows only in the destination are deleted.
//! MySQL/MariaDB to MySQL/MariaDB, or SQLite to SQLite.
//!
//! Both sides are read in primary-key order a page at a time (keyset paging, never OFFSET) and
//! merge-joined, so memory holds two pages and a few sample rows however big the tables are.
//! Values are carried exactly as the driver returned them and bound back unchanged.
//!
//! The order the server returns rows in must be the order Rust compares keys in. Every row taken
//! from a side is checked to be strictly greater than the one before; when it isn't (a
//! case-insensitive collation, say), the table is read again with a byte-wise order, which is
//! slower because it can't use the primary-key index. Row counts are checked at the end, so a
//! row can't be skipped silently.

use super::meta::{self, ObjectKind, quote_mysql, quote_sqlite};
use super::query::{hex, mysql_message};
use super::{Backend, SessionHandle};
use crate::conn::model::{Connection, Engine};
use mysql_async::prelude::*;
use serde::Serialize;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering as Atomic};
use std::sync::{Arc, Mutex as StdMutex};

/// Rows read per query from each side, at most.
pub const PAGE: usize = 2_000;
/// Bytes of values per page and side, about: pages of wide rows (big text or blobs) get fewer rows.
pub const PAGE_BYTES: usize = 8 << 20;
/// Rows in the first page of a table, before its row size is known; later pages grow 4x at most.
const FIRST_PAGE: usize = 16;
/// Bound values per write statement at most (SQLite allows 32,766, MySQL 65,535).
const MAX_PARAMS: usize = 30_000;
/// Rows per INSERT or DELETE statement at most.
const MAX_BATCH: usize = 500;
/// Bytes of values per statement at most (MySQL 5.7's max_allowed_packet is 4 MB by default).
const MAX_BYTES: usize = 1 << 20;
/// Example rows kept per kind (insert, update, delete) and table, for the preview.
const SAMPLES: usize = 5;
/// Columns shown for an inserted or deleted sample row.
const SAMPLE_COLUMNS: usize = 8;
/// Sample values longer than this are cut.
const SAMPLE_CHARS: usize = 120;
/// The savepoint each table is applied under (undone to re-read a table in byte order).
const SAVEPOINT: &str = "tb_sync_table";

// ---------- values ----------

/// One value as the driver returned it; written back unchanged, so every type round-trips.
/// MySQL strings and binary strings both come as `Text` (bytes); SQLite keeps its storage class.
#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Int(i64),
    UInt(u64),
    Float(f32),
    Double(f64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
    /// year, month, day, hour, minute, second, microsecond (MySQL).
    Date(u16, u8, u8, u8, u8, u8, u32),
    /// negative, days, hours, minutes, seconds, microseconds (MySQL).
    Time(bool, u32, u8, u8, u8, u32),
}

impl Val {
    fn from_mysql(v: mysql_async::Value) -> Val {
        use mysql_async::Value as V;
        match v {
            V::NULL => Val::Null,
            V::Bytes(b) => Val::Text(b),
            V::Int(i) => Val::Int(i),
            V::UInt(u) => i64::try_from(u).map(Val::Int).unwrap_or(Val::UInt(u)),
            V::Float(f) => Val::Float(f),
            V::Double(d) => Val::Double(d),
            V::Date(y, m, d, h, i, s, us) => Val::Date(y, m, d, h, i, s, us),
            V::Time(neg, days, h, i, s, us) => Val::Time(neg, days, h, i, s, us),
        }
    }

    fn to_mysql(&self) -> mysql_async::Value {
        use mysql_async::Value as V;
        match self {
            Val::Null => V::NULL,
            Val::Int(i) => V::Int(*i),
            Val::UInt(u) => V::UInt(*u),
            Val::Float(f) => V::Float(*f),
            Val::Double(d) => V::Double(*d),
            Val::Text(b) | Val::Blob(b) => V::Bytes(b.clone()),
            Val::Date(y, m, d, h, i, s, us) => V::Date(*y, *m, *d, *h, *i, *s, *us),
            Val::Time(neg, days, h, i, s, us) => V::Time(*neg, *days, *h, *i, *s, *us),
        }
    }

    fn from_sqlite(v: rusqlite::types::ValueRef<'_>) -> Val {
        use rusqlite::types::ValueRef as R;
        match v {
            R::Null => Val::Null,
            R::Integer(i) => Val::Int(i),
            R::Real(f) => Val::Double(f),
            R::Text(t) => Val::Text(t.to_vec()),
            R::Blob(b) => Val::Blob(b.to_vec()),
        }
    }

    /// The value as shown in a preview: `None` for NULL, hex for binary data.
    pub fn display(&self) -> Option<String> {
        Some(match self {
            Val::Null => return None,
            Val::Int(i) => i.to_string(),
            Val::UInt(u) => u.to_string(),
            Val::Float(f) => f.to_string(),
            Val::Double(d) => d.to_string(),
            Val::Text(b) => match std::str::from_utf8(b) {
                Ok(s) => s.to_string(),
                Err(_) => hex(b),
            },
            Val::Blob(b) => hex(b),
            Val::Date(y, m, d, h, i, s, us) => {
                let mut t = format!("{y:04}-{m:02}-{d:02}");
                if (*h, *i, *s, *us) != (0, 0, 0, 0) {
                    t.push_str(&format!(" {h:02}:{i:02}:{s:02}"));
                }
                if *us > 0 {
                    t.push_str(&format!(".{us:06}"));
                }
                t
            }
            Val::Time(neg, days, h, i, s, us) => {
                let hours = *days * 24 + u32::from(*h);
                let frac = if *us > 0 { format!(".{us:06}") } else { String::new() };
                format!("{}{hours:02}:{i:02}:{s:02}{frac}", if *neg { "-" } else { "" })
            }
        })
    }

    fn rank(&self) -> u8 {
        match self {
            Val::Null => 0,
            Val::Int(_) | Val::UInt(_) | Val::Float(_) | Val::Double(_) => 1,
            Val::Date(..) => 2,
            Val::Time(..) => 3,
            Val::Text(_) => 4,
            Val::Blob(_) => 5,
        }
    }
}

impl rusqlite::ToSql for Val {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        use rusqlite::types::{ToSqlOutput as O, Value, ValueRef};
        Ok(match self {
            Val::Null => O::Borrowed(ValueRef::Null),
            Val::Int(i) => O::Owned(Value::Integer(*i)),
            Val::UInt(u) => O::Owned(Value::Real(*u as f64)),
            Val::Float(f) => O::Owned(Value::Real(f64::from(*f))),
            Val::Double(d) => O::Owned(Value::Real(*d)),
            Val::Text(b) => O::Borrowed(ValueRef::Text(b)),
            Val::Blob(b) => O::Borrowed(ValueRef::Blob(b)),
            Val::Date(..) | Val::Time(..) => O::Owned(Value::Text(self.display().unwrap_or_default())),
        })
    }
}

fn signed_micros(neg: bool, days: u32, h: u8, i: u8, s: u8, us: u32) -> i128 {
    let total = ((i128::from(days) * 24 + i128::from(h)) * 60 + i128::from(i)) * 60 + i128::from(s);
    let micros = total * 1_000_000 + i128::from(us);
    if neg { -micros } else { micros }
}

/// Key order, the same as the servers sort in (byte-wise for strings): NULL, numbers, dates,
/// times, text, blobs (SQLite's order of storage classes).
pub fn cmp_val(a: &Val, b: &Val) -> Ordering {
    use Val::*;
    match (a, b) {
        (Int(x), Int(y)) => x.cmp(y),
        (UInt(x), UInt(y)) => x.cmp(y),
        (Int(x), UInt(y)) => i128::from(*x).cmp(&i128::from(*y)),
        (UInt(x), Int(y)) => i128::from(*x).cmp(&i128::from(*y)),
        (Int(_) | UInt(_) | Float(_) | Double(_), Int(_) | UInt(_) | Float(_) | Double(_)) => {
            let f = |v: &Val| match v {
                Int(i) => *i as f64,
                UInt(u) => *u as f64,
                Float(f) => f64::from(*f),
                Double(d) => *d,
                _ => 0.0,
            };
            f(a).partial_cmp(&f(b)).unwrap_or(Ordering::Equal)
        }
        (Date(..), Date(..)) => {
            let t = |v: &Val| match v {
                Date(y, m, d, h, i, s, us) => (*y, *m, *d, *h, *i, *s, *us),
                _ => Default::default(),
            };
            t(a).cmp(&t(b))
        }
        (Time(n1, d1, h1, i1, s1, u1), Time(n2, d2, h2, i2, s2, u2)) => {
            signed_micros(*n1, *d1, *h1, *i1, *s1, *u1).cmp(&signed_micros(*n2, *d2, *h2, *i2, *s2, *u2))
        }
        (Text(x), Text(y)) | (Blob(x), Blob(y)) => x.cmp(y),
        _ => a.rank().cmp(&b.rank()),
    }
}

pub fn cmp_key(a: &[Val], b: &[Val]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        match cmp_val(x, y) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    a.len().cmp(&b.len())
}

// ---------- connections: family, same target, local or remote ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Mysql,
    Sqlite,
}

pub fn family(s: &SessionHandle) -> Result<Family, String> {
    match s.backend {
        Backend::Mysql(_) => Ok(Family::Mysql),
        Backend::Sqlite(_) => Ok(Family::Sqlite),
        Backend::Mongo(_) => Err(
            "MongoDB can't be synced yet. Sync works between MySQL/MariaDB databases, or between SQLite files.".into(),
        ),
    }
}

/// A tag that marks a production server ("production", "prod", "PROD-EU", "live", "Live-EU").
pub fn production_tag(tag: Option<&str>) -> bool {
    let t = tag.unwrap_or("").trim().to_ascii_lowercase();
    t.contains("prod") || t.contains("live")
}

/// The connection is tagged Local: the user says it's a copy on this computer.
fn local_tag(tag: Option<&str>) -> bool {
    tag.unwrap_or("").trim().eq_ignore_ascii_case("local")
}

fn loopback(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    matches!(h.as_str(), "localhost" | "127.0.0.1" | "::1")
}

/// A destination is local when it's a SQLite file, or a server at localhost, 127.0.0.1 or ::1,
/// reached without an SSH tunnel and tagged Local; and its tag isn't production-like.
/// A server on localhost isn't local by itself: production is often reached through a port on
/// localhost (an `ssh -L` tunnel, cloud-sql-proxy, kubectl port-forward, Docker), so the user has
/// to say it's a local copy. Everything else is remote: writing to it needs Danger mode.
pub fn is_local(c: &Connection) -> bool {
    if production_tag(c.tag.as_deref()) {
        return false;
    }
    match c.engine {
        Engine::Sqlite => true,
        _ => !c.ssh.enabled && loopback(&c.host) && local_tag(c.tag.as_deref()),
    }
}

/// What a side really points at, so two saved connections to the same database are caught.
fn target_id(s: &SessionHandle, database: &str) -> String {
    match &s.backend {
        Backend::Sqlite(b) => {
            let p = std::fs::canonicalize(&b.path).unwrap_or_else(|_| b.path.clone());
            let p = p.to_string_lossy().into_owned();
            format!("sqlite:{}:{database}", if cfg!(windows) { p.to_lowercase() } else { p })
        }
        _ => {
            let c = &s.connection;
            let host = if loopback(&c.host) { "127.0.0.1".to_string() } else { c.host.trim().to_ascii_lowercase() };
            let via = if c.ssh.enabled { format!("{}:{}>", c.ssh.host.trim().to_ascii_lowercase(), c.ssh.port) } else { String::new() };
            format!("server:{via}{host}:{}:{}", c.effective_port(), database.to_ascii_lowercase())
        }
    }
}

/// Both sides must be the same kind of database and not the same database.
pub fn check_pair(src: &Side<'_>, dst: &Side<'_>) -> Result<Family, String> {
    let (a, b) = (family(src.session)?, family(dst.session)?);
    if a != b {
        return Err(format!(
            "Sync works only between the same kind of database: {} to {} isn't supported.",
            src.session.connection.engine.label(),
            dst.session.connection.engine.label()
        ));
    }
    if a == Family::Sqlite && (src.database != "main" || dst.database != "main") {
        return Err("Only the main database of a SQLite file can be synced.".into());
    }
    if target_id(src.session, src.database) == target_id(dst.session, dst.database) {
        return Err("The source and the destination are the same database.".into());
    }
    if let Backend::Sqlite(b) = &dst.session.backend {
        if b.read_only {
            return Err("The destination SQLite file is opened read-only (it's on a network or WSL path).".into());
        }
    }
    Ok(a)
}

// ---------- safety rules (checked here, whatever the dialog shows) ----------

/// The tables of a plan that Apply touches: those with planned changes, and those to create.
pub fn to_apply(plan: &[TablePlan]) -> Vec<&TablePlan> {
    plan.iter()
        .filter(|t| t.status == Status::Create || (t.status == Status::Sync && t.counts.changes() > 0))
        .collect()
}

/// The rules before applying a plan to `dest`: a remote destination needs Danger mode and its name
/// typed exactly; big deletes need to be confirmed. Returns whether to back up the destination
/// first (always for a remote one).
pub fn check_apply(
    dest: &Connection,
    plan: &[TablePlan],
    danger: bool,
    confirm: Option<&str>,
    backup: bool,
    allow_big_deletes: bool,
) -> Result<bool, String> {
    let tables = to_apply(plan);
    if tables.is_empty() {
        return Err("There's nothing to apply: the destination already matches.".into());
    }
    let local = is_local(dest);
    if !local {
        if !danger {
            return Err("The destination is a remote database. Turn on Danger mode to write to it.".into());
        }
        let name = dest.display_name();
        if confirm.map(str::trim) != Some(name.as_str()) {
            return Err(format!("Type the destination's name, {name}, to confirm."));
        }
    }
    if tables.iter().any(|t| t.big_delete) && !allow_big_deletes {
        return Err("Some tables would lose more than half of their rows. Confirm that first.".into());
    }
    Ok(backup || !local)
}

/// `20261129-153012-Shop_prod-shop.sql` (UTC time) for a backup made before a sync.
pub fn backup_file_name(connection: &str, database: &str, secs: u64) -> String {
    let stamp = crate::paths::utc_stamp(secs); // "2026-11-29 15:30 UTC"
    let digits: String = stamp.chars().filter(char::is_ascii_digit).collect();
    let time = format!("{}-{}{:02}", &digits[..8], &digits[8..12], secs % 60);
    format!("{time}-{}-{}.sql", safe_name(connection), safe_name(database))
}

fn safe_name(s: &str) -> String {
    let out: String = s.chars().map(|c| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '_' }).collect();
    let out: String = out.trim_matches(['.', '_']).chars().take(60).collect();
    if out.is_empty() { "db".into() } else { out }
}

// ---------- plans and results ----------

/// One side of a sync.
#[derive(Clone, Copy)]
pub struct Side<'a> {
    pub session: &'a SessionHandle,
    pub database: &'a str,
}

/// Cancel flag, progress and page size for a run.
pub struct Ctl<'a> {
    pub cancel: &'a AtomicBool,
    pub progress: &'a (dyn Fn(Progress) + Send + Sync),
    /// Rows per page at most (`PAGE`; tests use small pages).
    pub page: usize,
    /// Bytes per page and side, about (`PAGE_BYTES`).
    pub page_bytes: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    /// "plan" or "apply".
    pub phase: &'static str,
    pub table: String,
    /// 1-based position of the table in the run.
    pub index: usize,
    pub tables: usize,
    /// Source rows read so far in this table.
    pub rows: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Exists on both sides and can be mirrored.
    Sync,
    /// Missing in the destination; created from the source's definition.
    Create,
    /// Can't be synced; `reason` says why.
    Refused,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub insert: u64,
    pub update: u64,
    pub delete: u64,
    pub unchanged: u64,
    pub source_rows: u64,
    pub dest_rows: u64,
}

impl Counts {
    pub fn changes(&self) -> u64 {
        self.insert + self.update + self.delete
    }
    /// The table would lose more than half of its rows, or all of them.
    pub fn big_delete(&self) -> bool {
        self.delete > 0 && (self.delete * 2 > self.dest_rows || self.delete == self.dest_rows)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SampleValue {
    pub column: String,
    /// Omitted for an inserted row; `null` is SQL NULL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<Option<String>>,
    /// Omitted for a deleted row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<Option<String>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sample {
    pub key: Vec<Option<String>>,
    pub values: Vec<SampleValue>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Samples {
    pub insert: Vec<Sample>,
    pub update: Vec<Sample>,
    pub delete: Vec<Sample>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TablePlan {
    pub table: String,
    /// The table's name in the destination (its own spelling).
    pub dest_table: String,
    pub status: Status,
    pub reason: Option<String>,
    pub warnings: Vec<String>,
    pub keys: Vec<String>,
    pub counts: Counts,
    pub big_delete: bool,
    /// Rows had to be read in byte order (the key's collation isn't byte-wise).
    pub exact: bool,
    pub samples: Samples,
}

/// A table to apply, from a plan.
#[derive(Debug, Clone)]
pub struct ApplyTable {
    pub table: String,
    /// Read in byte order straight away (the plan needed it).
    pub exact: bool,
    /// Deletes the plan showed; deleting more means the data changed, so the run stops.
    pub planned_deletes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ApplyOptions {
    pub create_missing: bool,
    /// The user confirmed tables losing more than half (or all) of their rows.
    pub allow_big_deletes: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableResult {
    pub table: String,
    pub created: bool,
    pub counts: Counts,
}

// ---------- columns ----------

#[derive(Debug, Clone)]
struct Col {
    name: String,
    type_name: String,
    /// MySQL DATA_TYPE (lower case); SQLite: the declared type.
    data_type: String,
    nullable: bool,
    has_default: bool,
    generated: bool,
    auto: bool,
    /// Position in the primary key (1-based), 0 when not part of it.
    pk: u32,
}

fn row_text(r: &mysql_async::Row, i: usize) -> Option<String> {
    r.get_opt::<Option<String>, usize>(i).and_then(Result::ok).flatten()
}

fn row_int(r: &mysql_async::Row, i: usize) -> i64 {
    r.get_opt::<Option<i64>, usize>(i).and_then(Result::ok).flatten().unwrap_or(0)
}

use super::meta::mysql_generated;

async fn load_columns(s: &SessionHandle, database: &str, table: &str) -> Result<Vec<Col>, String> {
    match &s.backend {
        Backend::Mysql(b) => {
            let mut c = b.pool.get_conn().await.map_err(|e| mysql_message(&e))?;
            let rows: Vec<mysql_async::Row> = c
                .exec(
                    "SELECT c.COLUMN_NAME, c.COLUMN_TYPE, c.DATA_TYPE, c.IS_NULLABLE, c.COLUMN_DEFAULT IS NOT NULL, \
                     c.EXTRA, COALESCE(k.ORDINAL_POSITION, 0) \
                     FROM information_schema.COLUMNS c LEFT JOIN information_schema.KEY_COLUMN_USAGE k \
                     ON k.TABLE_SCHEMA = c.TABLE_SCHEMA AND k.TABLE_NAME = c.TABLE_NAME AND k.COLUMN_NAME = c.COLUMN_NAME \
                     AND k.CONSTRAINT_NAME = 'PRIMARY' \
                     WHERE c.TABLE_SCHEMA = ? AND c.TABLE_NAME = ? ORDER BY c.ORDINAL_POSITION",
                    (database, table),
                )
                .await
                .map_err(|e| mysql_message(&e))?;
            Ok(rows
                .iter()
                .map(|r| {
                    let extra = row_text(r, 5).unwrap_or_default().to_ascii_lowercase();
                    Col {
                        name: row_text(r, 0).unwrap_or_default(),
                        type_name: row_text(r, 1).unwrap_or_default(),
                        data_type: row_text(r, 2).unwrap_or_default().to_ascii_lowercase(),
                        nullable: row_text(r, 3).unwrap_or_default().eq_ignore_ascii_case("YES"),
                        has_default: row_int(r, 4) != 0,
                        generated: mysql_generated(&extra),
                        auto: extra.contains("auto_increment"),
                        pk: row_int(r, 6).max(0) as u32,
                    }
                })
                .collect())
        }
        Backend::Sqlite(b) => {
            let b = b.clone();
            let sql = format!("PRAGMA {}.table_xinfo({})", quote_sqlite(database), quote_sqlite(table));
            tokio::task::spawn_blocking(move || {
                let conn = b.conn.lock().map_err(|e| e.to_string())?;
                let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
                let cols = stmt
                    .query_map([], |r| {
                        let ty: String = r.get::<_, Option<String>>(2)?.unwrap_or_default();
                        let pk: i64 = r.get(5)?;
                        let hidden: i64 = r.get(6)?;
                        Ok((
                            hidden,
                            Col {
                                name: r.get(1)?,
                                data_type: ty.to_ascii_lowercase(),
                                type_name: ty.to_ascii_lowercase(),
                                nullable: r.get::<_, i64>(3)? == 0,
                                has_default: r.get::<_, Option<String>>(4)?.is_some(),
                                generated: hidden == 2 || hidden == 3,
                                auto: pk == 1 && ty.eq_ignore_ascii_case("INTEGER"),
                                pk: pk.max(0) as u32,
                            },
                        ))
                    })
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    // Hidden columns of virtual tables aren't data.
                    .filter(|(hidden, _)| *hidden != 1)
                    .map(|(_, c)| c)
                    .collect();
                Ok(cols)
            })
            .await
            .map_err(|e| e.to_string())?
        }
        Backend::Mongo(_) => Err("MongoDB can't be synced yet.".into()),
    }
}

/// Key columns in primary-key order, then the other columns that are written.
fn key_first(cols: &[Col]) -> Vec<Col> {
    let mut keys: Vec<Col> = cols.iter().filter(|c| c.pk > 0).cloned().collect();
    keys.sort_by_key(|c| c.pk);
    keys.extend(cols.iter().filter(|c| c.pk == 0 && !c.generated).cloned());
    keys
}

/// What a table needs: the columns of both sides compared. `Err` is the reason it can't be synced.
struct Analysis {
    /// Source columns to read and write, key first.
    cols: Vec<Col>,
    /// The destination's own type info for the same columns (same order).
    dst_cols: Option<Vec<Col>>,
    key_len: usize,
    warnings: Vec<String>,
}

fn analyze(table: &str, src: &[Col], dst: Option<&[Col]>) -> Result<Analysis, String> {
    if src.is_empty() {
        return Err(format!("{table} isn't in the source database."));
    }
    let cols = key_first(src);
    let key_len = cols.iter().filter(|c| c.pk > 0).count();
    if key_len == 0 {
        return Err("It has no primary key, so rows can't be matched between the two databases.".into());
    }
    let mut warnings: Vec<String> = src
        .iter()
        .filter(|c| c.generated)
        .map(|c| format!("{} is computed in the source, so it isn't copied.", c.name))
        .collect();
    let Some(dst) = dst else {
        return Ok(Analysis { cols, dst_cols: None, key_len, warnings });
    };
    let find = |name: &str| dst.iter().find(|d| d.name.eq_ignore_ascii_case(name));

    let src_keys: Vec<String> = cols[..key_len].iter().map(|c| c.name.to_lowercase()).collect();
    let mut dst_keys: Vec<(u32, String)> = dst.iter().filter(|c| c.pk > 0).map(|c| (c.pk, c.name.to_lowercase())).collect();
    dst_keys.sort();
    let dst_keys: Vec<String> = dst_keys.into_iter().map(|(_, n)| n).collect();
    if src_keys != dst_keys {
        return Err(format!(
            "The primary keys differ: ({}) in the source, ({}) in the destination.",
            src_keys.join(", "),
            if dst_keys.is_empty() { "none".to_string() } else { dst_keys.join(", ") }
        ));
    }
    let mut dst_cols = Vec::with_capacity(cols.len());
    for c in &cols {
        let Some(d) = find(&c.name) else {
            return Err(format!("The destination has no column {}.", c.name));
        };
        if d.generated {
            return Err(format!("{} is computed in the destination, so it can't be written.", c.name));
        }
        if !d.type_name.eq_ignore_ascii_case(&c.type_name) {
            warnings.push(format!("{} is {} in the source but {} in the destination.", c.name, c.type_name, d.type_name));
        }
        dst_cols.push(d.clone());
    }
    for d in dst.iter().filter(|d| !cols.iter().any(|c| c.name.eq_ignore_ascii_case(&d.name))) {
        if d.generated || d.nullable || d.has_default || d.auto {
            warnings.push(format!("{} exists only in the destination; it's left as it is.", d.name));
        } else {
            return Err(format!(
                "{} exists only in the destination and needs a value (NOT NULL without a default).",
                d.name
            ));
        }
    }
    Ok(Analysis { cols, dst_cols: Some(dst_cols), key_len, warnings })
}

// ---------- SQL ----------

/// MySQL types whose natural order is the order Rust compares their values in.
fn mysql_native_order(data_type: &str) -> bool {
    matches!(
        data_type,
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "year" | "float" | "double" | "real"
            | "date" | "datetime" | "timestamp" | "time" | "binary" | "varbinary" | "tinyblob" | "blob"
            | "mediumblob" | "longblob" | "bit"
    )
}

/// The statements for one table on one side.
#[derive(Debug, Clone)]
struct TableSql {
    from: String,
    /// Quoted column names, key first.
    cols: Vec<String>,
    key_len: usize,
    /// Key order: as stored (uses the primary-key index) and byte-wise.
    fast: Vec<String>,
    exact: Vec<String>,
}

impl TableSql {
    fn new(family: Family, database: &str, table: &str, cols: &[Col], key_len: usize) -> Self {
        let q = |s: &str| match family {
            Family::Mysql => quote_mysql(s),
            Family::Sqlite => quote_sqlite(s),
        };
        let quoted: Vec<String> = cols.iter().map(|c| q(&c.name)).collect();
        let fast = quoted[..key_len].to_vec();
        let exact = cols[..key_len]
            .iter()
            .zip(&fast)
            .map(|(c, name)| match family {
                Family::Mysql if mysql_native_order(&c.data_type) => name.clone(),
                Family::Mysql => format!("CAST(CONVERT({name} USING utf8mb4) AS BINARY)"),
                Family::Sqlite => format!("{name} COLLATE BINARY"),
            })
            .collect();
        TableSql { from: format!("{}.{}", q(database), q(table)), cols: quoted, key_len, fast, exact }
    }

    fn order(&self, exact: bool) -> &[String] {
        if exact { &self.exact } else { &self.fast }
    }

    /// One page in key order, after `after` when given.
    fn select(&self, exact: bool, after: bool, limit: usize) -> String {
        let keys = self.order(exact);
        let mut sql = format!("SELECT {} FROM {}", self.cols.join(", "), self.from);
        if after {
            sql.push_str(" WHERE ");
            sql.push_str(&keyset(keys));
        }
        sql.push_str(&format!(" ORDER BY {} LIMIT {limit}", keys.join(", ")));
        sql
    }

    fn count(&self) -> String {
        format!("SELECT COUNT(*) FROM {}", self.from)
    }

    fn insert(&self, rows: usize) -> String {
        let one = format!("({})", vec!["?"; self.cols.len()].join(", "));
        format!("INSERT INTO {} ({}) VALUES {}", self.from, self.cols.join(", "), vec![one; rows].join(", "))
    }

    fn key_match(&self) -> String {
        self.cols[..self.key_len].iter().map(|k| format!("{k} = ?")).collect::<Vec<_>>().join(" AND ")
    }

    /// Sets every non-key column, not just the ones that differ: a destination column with
    /// `ON UPDATE CURRENT_TIMESTAMP` would otherwise get a new value and no longer match.
    fn update(&self) -> String {
        let sets: Vec<String> = self.cols[self.key_len..].iter().map(|c| format!("{c} = ?")).collect();
        format!("UPDATE {} SET {} WHERE {}", self.from, sets.join(", "), self.key_match())
    }

    fn delete(&self, rows: usize) -> String {
        if self.key_len == 1 {
            format!("DELETE FROM {} WHERE {} IN ({})", self.from, self.cols[0], vec!["?"; rows].join(", "))
        } else {
            let one = format!("({})", self.key_match());
            format!("DELETE FROM {} WHERE {}", self.from, vec![one; rows].join(" OR "))
        }
    }

    fn insert_batch(&self) -> usize {
        (MAX_PARAMS / self.cols.len().max(1)).clamp(1, MAX_BATCH)
    }

    fn delete_batch(&self) -> usize {
        (MAX_PARAMS / self.key_len.max(1)).clamp(1, MAX_BATCH)
    }
}

/// `k1 > ?` for one key column; `k1 >= ? AND ((k1 > ?) OR (k1 = ? AND k2 > ?) …)` for several.
fn keyset(keys: &[String]) -> String {
    let ors: Vec<String> = (0..keys.len())
        .map(|j| {
            let mut parts: Vec<String> = keys[..j].iter().map(|k| format!("{k} = ?")).collect();
            parts.push(format!("{} > ?", keys[j]));
            parts.join(" AND ")
        })
        .collect();
    if keys.len() == 1 {
        ors.into_iter().next().unwrap_or_default()
    } else {
        format!("{} >= ? AND ({})", keys[0], ors.iter().map(|o| format!("({o})")).collect::<Vec<_>>().join(" OR "))
    }
}

/// The values for `keyset`, in placeholder order.
fn keyset_params(last: &[Val]) -> Vec<Val> {
    let mut out = Vec::new();
    if last.len() > 1 {
        out.push(last[0].clone());
    }
    for j in 0..last.len() {
        out.extend(last[..=j].iter().cloned());
    }
    out
}

// ---------- one connection per side ----------

/// The destination's sql_mode for the run: rows with id 0 keep it (NO_AUTO_VALUE_ON_ZERO), and
/// zero dates (`0000-00-00`) the source holds can be written. Strict mode stays as it was.
pub fn writer_sql_mode(current: &str) -> String {
    let mut modes: Vec<&str> = current
        .split(',')
        .map(str::trim)
        .filter(|m| {
            !m.is_empty() && !matches!(m.to_ascii_uppercase().as_str(), "NO_ZERO_DATE" | "NO_ZERO_IN_DATE" | "NO_AUTO_VALUE_ON_ZERO")
        })
        .collect();
    modes.push("NO_AUTO_VALUE_ON_ZERO");
    modes.join(",")
}

/// A connection of its own for the run: a read-only snapshot of the source, or the destination
/// writer. Nothing else uses it, so session settings and the transaction don't leak.
enum Link {
    Mysql(Option<mysql_async::Conn>),
    Sqlite(Arc<StdMutex<rusqlite::Connection>>),
}

fn sqlite_err(e: rusqlite::Error) -> String {
    e.to_string()
}

impl Link {
    async fn open(s: &SessionHandle, write: bool) -> Result<Link, String> {
        match &s.backend {
            Backend::Mysql(b) => {
                let mut c = b.pool.get_conn().await.map_err(|e| mysql_message(&e))?;
                // Both sides in UTC, so TIMESTAMP values don't shift between servers in different zones.
                c.query_drop("SET SESSION time_zone = '+00:00'").await.map_err(|e| mysql_message(&e))?;
                if write {
                    let mode: Option<String> = c.query_first("SELECT @@SESSION.sql_mode").await.map_err(|e| mysql_message(&e))?;
                    c.exec_drop("SET SESSION sql_mode = ?", (writer_sql_mode(mode.as_deref().unwrap_or("")),))
                        .await
                        .map_err(|e| mysql_message(&e))?;
                    c.query_drop("SET SESSION foreign_key_checks = 0").await.map_err(|e| mysql_message(&e))?;
                    // No statement of the run ever commits on its own: if the server rolls the
                    // transaction back by itself (a deadlock, say), whatever runs after that opens
                    // a new transaction, which is rolled back too, rather than being committed.
                    c.query_drop("SET SESSION autocommit = 0").await.map_err(|e| mysql_message(&e))?;
                } else {
                    c.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY")
                        .await
                        .map_err(|e| mysql_message(&e))?;
                }
                Ok(Link::Mysql(Some(c)))
            }
            Backend::Sqlite(b) => {
                if write && b.read_only {
                    return Err("The destination SQLite file is opened read-only.".into());
                }
                let path = b.path.clone();
                let conn = tokio::task::spawn_blocking(move || {
                    use rusqlite::OpenFlags as F;
                    let flags = if write { F::SQLITE_OPEN_READ_WRITE } else { F::SQLITE_OPEN_READ_ONLY } | F::SQLITE_OPEN_NO_MUTEX;
                    let c = rusqlite::Connection::open_with_flags(&path, flags)
                        .map_err(|e| format!("Could not open {}: {e}", path.display()))?;
                    c.busy_timeout(std::time::Duration::from_secs(5)).map_err(sqlite_err)?;
                    if write {
                        // The bundled SQLite enforces foreign keys by default, and ON DELETE CASCADE
                        // or SET NULL would then change tables the user didn't select. Off for this
                        // connection only (the pragma does nothing inside a transaction, so now).
                        c.execute_batch("PRAGMA foreign_keys = OFF").map_err(sqlite_err)?;
                    } else {
                        // One read transaction: every page comes from the same snapshot.
                        c.execute_batch("BEGIN").map_err(sqlite_err)?;
                    }
                    Ok::<_, String>(c)
                })
                .await
                .map_err(|e| e.to_string())??;
                Ok(Link::Sqlite(Arc::new(StdMutex::new(conn))))
            }
            Backend::Mongo(_) => Err("MongoDB can't be synced yet.".into()),
        }
    }

    fn mysql(c: &mut Option<mysql_async::Conn>) -> Result<&mut mysql_async::Conn, String> {
        c.as_mut().ok_or_else(|| "The connection was closed.".to_string())
    }

    async fn rows(&mut self, sql: String, params: Vec<Val>) -> Result<Vec<Vec<Val>>, String> {
        match self {
            Link::Mysql(c) => {
                let c = Self::mysql(c)?;
                let params = if params.is_empty() {
                    mysql_async::Params::Empty
                } else {
                    mysql_async::Params::Positional(params.iter().map(Val::to_mysql).collect())
                };
                let rows: Vec<mysql_async::Row> = c.exec(sql, params).await.map_err(|e| mysql_message(&e))?;
                Ok(rows.into_iter().map(|r| r.unwrap().into_iter().map(Val::from_mysql).collect()).collect())
            }
            Link::Sqlite(c) => {
                let c = c.clone();
                tokio::task::spawn_blocking(move || {
                    let conn = c.lock().map_err(|e| e.to_string())?;
                    let mut stmt = conn.prepare_cached(&sql).map_err(sqlite_err)?;
                    let n = stmt.column_count();
                    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter())).map_err(sqlite_err)?;
                    let mut out = Vec::new();
                    while let Some(r) = rows.next().map_err(sqlite_err)? {
                        let mut row = Vec::with_capacity(n);
                        for i in 0..n {
                            row.push(Val::from_sqlite(r.get_ref(i).map_err(sqlite_err)?));
                        }
                        out.push(row);
                    }
                    Ok(out)
                })
                .await
                .map_err(|e| e.to_string())?
            }
        }
    }

    /// Run one statement; returns the rows it affected (matched, for MySQL updates).
    async fn exec(&mut self, sql: String, params: Vec<Val>) -> Result<u64, String> {
        match self {
            Link::Mysql(c) => {
                let c = Self::mysql(c)?;
                let params = mysql_async::Params::Positional(params.iter().map(Val::to_mysql).collect());
                c.exec_drop(sql, params).await.map_err(|e| mysql_message(&e))?;
                Ok(c.affected_rows())
            }
            Link::Sqlite(c) => {
                let c = c.clone();
                tokio::task::spawn_blocking(move || {
                    let conn = c.lock().map_err(|e| e.to_string())?;
                    let mut stmt = conn.prepare_cached(&sql).map_err(sqlite_err)?;
                    stmt.execute(rusqlite::params_from_iter(params.iter())).map(|n| n as u64).map_err(sqlite_err)
                })
                .await
                .map_err(|e| e.to_string())?
            }
        }
    }

    /// Statements without values (transactions, savepoints, DDL).
    async fn batch(&mut self, sql: String) -> Result<(), String> {
        match self {
            Link::Mysql(c) => Self::mysql(c)?.query_drop(sql).await.map_err(|e| mysql_message(&e)),
            Link::Sqlite(c) => {
                let c = c.clone();
                tokio::task::spawn_blocking(move || c.lock().map_err(|e| e.to_string())?.execute_batch(&sql).map_err(sqlite_err))
                    .await
                    .map_err(|e| e.to_string())?
            }
        }
    }

    /// Whether the run's transaction is still open after a statement failed with `error`.
    /// SQLite says so itself. MySQL rolls the whole transaction back on a deadlock (1213) and,
    /// with innodb_rollback_on_timeout, on a lock wait timeout (1205); a lost connection ends it
    /// too. Other server errors undo only the failed statement.
    async fn still_in_transaction(&mut self, error: &str) -> bool {
        match self {
            Link::Mysql(_) => {
                error.contains("(MySQL error ") && !error.contains("(MySQL error 1213,") && !error.contains("(MySQL error 1205,")
            }
            Link::Sqlite(c) => {
                let c = c.clone();
                tokio::task::spawn_blocking(move || c.lock().map(|conn| !conn.is_autocommit()).unwrap_or(false))
                    .await
                    .unwrap_or(false)
            }
        }
    }

    async fn count(&mut self, t: &TableSql) -> Result<u64, String> {
        let rows = self.rows(t.count(), vec![]).await?;
        Ok(match rows.first().and_then(|r| r.first()) {
            Some(Val::Int(n)) => (*n).max(0) as u64,
            Some(Val::UInt(n)) => *n,
            Some(Val::Text(t)) => std::str::from_utf8(t).ok().and_then(|s| s.parse().ok()).unwrap_or(0),
            _ => 0,
        })
    }

    /// End the run: commit or roll back, then disconnect (the connection had its own settings).
    async fn close(self, commit: bool) -> Result<(), String> {
        match self {
            Link::Mysql(mut c) => {
                let Some(mut conn) = c.take() else { return Ok(()) };
                let r = conn.query_drop(if commit { "COMMIT" } else { "ROLLBACK" }).await.map_err(|e| mysql_message(&e));
                if r.is_err() && commit {
                    let _ = conn.query_drop("ROLLBACK").await;
                }
                let _ = conn.query_drop("SET SESSION foreign_key_checks = 1").await;
                let _ = conn.disconnect().await;
                r
            }
            Link::Sqlite(c) => tokio::task::spawn_blocking(move || {
                let conn = c.lock().map_err(|e| e.to_string())?;
                if conn.is_autocommit() {
                    return Ok(());
                }
                let r = conn.execute_batch(if commit { "COMMIT" } else { "ROLLBACK" }).map_err(sqlite_err);
                if r.is_err() && commit {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                r
            })
            .await
            .map_err(|e| e.to_string())?,
        }
    }
}

// ---------- reading in key order ----------

enum Fail {
    /// The rows didn't come back in the order Rust compares keys in: read again byte-wise.
    Order,
    Msg(String),
}

impl From<String> for Fail {
    fn from(s: String) -> Self {
        Fail::Msg(s)
    }
}

/// One side of the merge: the current page and the last key taken.
struct Cursor {
    page: Vec<Vec<Val>>,
    pos: usize,
    last_page: bool,
    last: Option<Vec<Val>>,
    seen: u64,
    key_len: usize,
    /// The biggest row read so far (bytes of values) and the rows asked for last time.
    max_row: usize,
    limit: usize,
}

/// Rows to ask for next: as many as fit in `page_bytes` going by the biggest row so far, at most
/// `page`, and at most 4x the last page (`FIRST_PAGE` to start with, the row size isn't known).
fn page_limit(page: usize, page_bytes: usize, max_row: usize, last_limit: usize) -> usize {
    let page = page.max(1);
    if last_limit == 0 {
        return page.min(FIRST_PAGE);
    }
    (page_bytes / max_row.max(1)).min(last_limit.saturating_mul(4)).clamp(1, page)
}

impl Cursor {
    fn new(key_len: usize, empty: bool) -> Self {
        Cursor { page: Vec::new(), pos: 0, last_page: empty, last: None, seen: 0, key_len, max_row: 0, limit: 0 }
    }

    /// Make sure a row is ready unless the side is exhausted. Returns true when it fetched a page.
    async fn fill(&mut self, link: &mut Link, t: &TableSql, exact: bool, ctl: &Ctl<'_>) -> Result<bool, Fail> {
        if self.pos < self.page.len() || self.last_page {
            return Ok(false);
        }
        let limit = page_limit(ctl.page, ctl.page_bytes, self.max_row, self.limit);
        let (sql, params) = match &self.last {
            None => (t.select(exact, false, limit), vec![]),
            Some(k) => (t.select(exact, true, limit), keyset_params(k)),
        };
        self.page = link.rows(sql, params).await?;
        self.pos = 0;
        self.limit = limit;
        self.last_page = self.page.len() < limit;
        self.max_row = self.page.iter().map(|r| row_bytes(r)).fold(self.max_row, usize::max);
        Ok(true)
    }

    fn head(&self) -> Option<&[Val]> {
        self.page.get(self.pos).map(|r| &r[..self.key_len])
    }

    fn take(&mut self, table: &str, names: &[String]) -> Result<Vec<Val>, Fail> {
        let row = std::mem::take(&mut self.page[self.pos]);
        self.pos += 1;
        let key = &row[..self.key_len];
        if key.iter().any(|v| *v == Val::Null) {
            return Err(Fail::Msg(format!("{table} has a NULL in the primary key of the row {}.", key_text(names, key))));
        }
        if let Some(last) = &self.last {
            if cmp_key(key, last) != Ordering::Greater {
                return Err(Fail::Order);
            }
        }
        self.last = Some(key.to_vec());
        self.seen += 1;
        Ok(row)
    }
}

fn short(v: &Val) -> Option<String> {
    v.display().map(|s| if s.chars().count() > SAMPLE_CHARS { format!("{}…", s.chars().take(SAMPLE_CHARS).collect::<String>()) } else { s })
}

/// `id = 5, lang = 'en'` for messages.
fn key_text(names: &[String], key: &[Val]) -> String {
    names
        .iter()
        .zip(key)
        .map(|(n, v)| match (v, short(v)) {
            (_, None) => format!("{n} = NULL"),
            (Val::Int(_) | Val::UInt(_) | Val::Float(_) | Val::Double(_), Some(s)) => format!("{n} = {s}"),
            (_, Some(s)) => format!("{n} = '{s}'"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Writes waiting to be sent, flushed in batches: deletes, then updates, then inserts.
#[derive(Default)]
struct Pending {
    deletes: Vec<Vec<Val>>,
    updates: Vec<Vec<Val>>,
    inserts: Vec<Vec<Val>>,
    insert_bytes: usize,
    update_bytes: usize,
}

fn val_bytes(v: &Val) -> usize {
    match v {
        Val::Text(b) | Val::Blob(b) => b.len() + 4,
        _ => 12,
    }
}

fn row_bytes(row: &[Val]) -> usize {
    row.iter().map(val_bytes).sum()
}

/// Split rows into statements of at most `max_rows` rows and about `MAX_BYTES` of values.
fn batches(rows: &[Vec<Val>], max_rows: usize) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    for (i, row) in rows.iter().enumerate() {
        let b = row_bytes(row);
        if i > start && (i - start >= max_rows || bytes + b > MAX_BYTES) {
            out.push(start..i);
            start = i;
            bytes = 0;
        }
        bytes += b;
    }
    if start < rows.len() {
        out.push(start..rows.len());
    }
    out
}

impl Pending {
    fn full(&self, t: &TableSql) -> bool {
        self.deletes.len() >= t.delete_batch()
            || self.inserts.len() >= t.insert_batch()
            || self.insert_bytes >= MAX_BYTES
            || self.updates.len() >= MAX_BATCH
            || self.update_bytes >= MAX_BYTES
    }

    fn insert(&mut self, row: Vec<Val>) {
        self.insert_bytes += row_bytes(&row);
        self.inserts.push(row);
    }

    fn update(&mut self, row: Vec<Val>) {
        self.update_bytes += row_bytes(&row);
        self.updates.push(row);
    }

    async fn flush(&mut self, link: &mut Link, t: &TableSql, table: &str, names: &[String]) -> Result<(), String> {
        let deletes = std::mem::take(&mut self.deletes);
        for range in batches(&deletes, t.delete_batch()) {
            let chunk = &deletes[range];
            let params: Vec<Val> = chunk.iter().flatten().cloned().collect();
            match link.exec(t.delete(chunk.len()), params).await {
                Ok(n) if n == chunk.len() as u64 => {}
                Ok(n) => {
                    return Err(format!(
                        "Deleting from {table} removed {n} rows instead of {}. The destination changed during the sync.",
                        chunk.len()
                    ));
                }
                Err(e) => return Err(replay(link, t, table, names, chunk, e, Kind::Delete).await),
            }
        }
        self.update_bytes = 0;
        for mut row in std::mem::take(&mut self.updates) {
            let key = row[..t.key_len].to_vec();
            // SET values first, then the key for WHERE: the row's own values, moved, not copied.
            row.rotate_left(t.key_len);
            match link.exec(t.update(), row).await {
                Ok(1) => {}
                Ok(n) => {
                    return Err(format!("Updating the row {} in {table} matched {n} rows instead of 1.", key_text(names, &key)));
                }
                Err(e) => return Err(format!("Updating the row {} in {table} failed: {e}", key_text(names, &key))),
            }
        }
        let inserts = std::mem::take(&mut self.inserts);
        self.insert_bytes = 0;
        for range in batches(&inserts, t.insert_batch()) {
            let chunk = &inserts[range];
            let params: Vec<Val> = chunk.iter().flatten().cloned().collect();
            if let Err(e) = link.exec(t.insert(chunk.len()), params).await {
                return Err(replay(link, t, table, names, chunk, e, Kind::Insert).await);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Insert,
    Delete,
}

/// A batch failed: run its rows one by one to name the row that fails (the transaction is rolled
/// back afterwards either way). Only while the transaction is still open: if the destination
/// already rolled it back, each replayed row would be a transaction of its own (SQLite) and
/// would stay, so the batch's error is returned as it is.
async fn replay(link: &mut Link, t: &TableSql, table: &str, names: &[String], rows: &[Vec<Val>], first: String, kind: Kind) -> String {
    let verb = match kind {
        Kind::Insert => "Inserting",
        Kind::Delete => "Deleting",
    };
    if rows.len() > 1 {
        for row in rows {
            if !link.still_in_transaction(&first).await {
                return format!("{verb} rows in {table} failed: {first}");
            }
            let r = match kind {
                Kind::Insert => link.exec(t.insert(1), row.clone()).await,
                Kind::Delete => link.exec(t.delete(1), row[..t.key_len].to_vec()).await,
            };
            if let Err(e) = r {
                return format!("{verb} the row {} in {table} failed: {e}", key_text(names, &row[..t.key_len]));
            }
        }
    }
    match rows.first() {
        Some(row) if rows.len() == 1 => format!("{verb} the row {} in {table} failed: {first}", key_text(names, &row[..t.key_len])),
        _ => format!("{verb} rows in {table} failed: {first}"),
    }
}

struct Diff {
    counts: Counts,
    samples: Samples,
}

fn sample_row(names: &[String], row: &[Val], key_len: usize, inserted: bool) -> Sample {
    Sample {
        key: row[..key_len].iter().map(short).collect(),
        values: names
            .iter()
            .zip(row)
            .skip(key_len)
            .take(SAMPLE_COLUMNS)
            .map(|(n, v)| SampleValue {
                column: n.clone(),
                before: if inserted { None } else { Some(short(v)) },
                after: if inserted { Some(short(v)) } else { None },
            })
            .collect(),
    }
}

/// Merge-join one table. With `write`, the differences are applied on `dst` as they're found
/// (the caller holds the transaction); otherwise they're only counted and sampled.
#[allow(clippy::too_many_arguments)]
async fn diff_table(
    src: &mut Link,
    dst: &mut Link,
    ts: &TableSql,
    td: &TableSql,
    dst_missing: bool,
    exact: bool,
    write: bool,
    table: &str,
    names: &[String],
    ctl: &Ctl<'_>,
    at: (usize, usize),
) -> Result<Diff, Fail> {
    let k = ts.key_len;
    let mut s = Cursor::new(k, false);
    let mut d = Cursor::new(k, dst_missing);
    let mut out = Diff { counts: Counts::default(), samples: Samples::default() };
    let mut pending = Pending::default();
    let phase = if write { "apply" } else { "plan" };
    loop {
        if ctl.cancel.load(Atomic::SeqCst) {
            return Err(Fail::Msg("Cancelled.".into()));
        }
        if s.fill(src, ts, exact, ctl).await? {
            (ctl.progress)(Progress { phase, table: table.to_string(), index: at.0, tables: at.1, rows: s.seen });
        }
        d.fill(dst, td, exact, ctl).await?;
        let ord = match (s.head(), d.head()) {
            (None, None) => break,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(a), Some(b)) => cmp_key(a, b),
        };
        match ord {
            Ordering::Less => {
                let row = s.take(table, names)?;
                out.counts.insert += 1;
                if out.samples.insert.len() < SAMPLES {
                    out.samples.insert.push(sample_row(names, &row, k, true));
                }
                if write {
                    pending.insert(row);
                }
            }
            Ordering::Greater => {
                let row = d.take(table, names)?;
                out.counts.delete += 1;
                if out.samples.delete.len() < SAMPLES {
                    out.samples.delete.push(sample_row(names, &row, k, false));
                }
                if write {
                    pending.deletes.push(row[..k].to_vec());
                }
            }
            Ordering::Equal => {
                let a = s.take(table, names)?;
                let b = d.take(table, names)?;
                let changed: Vec<usize> = (k..a.len()).filter(|&i| a[i] != b[i]).collect();
                if changed.is_empty() {
                    out.counts.unchanged += 1;
                    continue;
                }
                out.counts.update += 1;
                if out.samples.update.len() < SAMPLES {
                    out.samples.update.push(Sample {
                        key: a[..k].iter().map(short).collect(),
                        values: changed
                            .iter()
                            .take(SAMPLE_COLUMNS)
                            .map(|&i| SampleValue { column: names[i].clone(), before: Some(short(&b[i])), after: Some(short(&a[i])) })
                            .collect(),
                    });
                }
                if write {
                    pending.update(a);
                }
            }
        }
        if write && pending.full(td) {
            pending.flush(dst, td, table, names).await?;
        }
    }
    if write {
        pending.flush(dst, td, table, names).await?;
    }
    out.counts.source_rows = s.seen;
    out.counts.dest_rows = d.seen;

    // Every row was seen exactly once (nothing skipped by the paging).
    let src_count = src.count(ts).await?;
    if src_count != s.seen {
        return Err(Fail::Msg(format!(
            "{table}: read {} rows from the source but it has {src_count}. The table changed while it was read, or its rows can't be read in one consistent order.",
            s.seen
        )));
    }
    if !dst_missing || write {
        let dst_count = dst.count(td).await?;
        let expected = if write { s.seen } else { d.seen };
        if dst_count != expected {
            return Err(Fail::Msg(format!(
                "{table}: the destination has {dst_count} rows where {expected} were expected. It changed during the sync, or its rows can't be read in one consistent order."
            )));
        }
    }
    Ok(out)
}

// ---------- plan ----------

async fn table_names(s: &SessionHandle, database: &str) -> Result<Vec<String>, String> {
    Ok(meta::objects(s, database, true)
        .await?
        .into_iter()
        .filter(|o| o.kind == ObjectKind::Table)
        .map(|o| o.name)
        .collect())
}

/// What one table needs, or why it can't be synced.
struct Prepared {
    table: String,
    /// The destination's spelling of the name (MySQL on Linux is case-sensitive).
    dst_table: String,
    analysis: Result<Analysis, String>,
    dst_exists: bool,
}

/// The destination table for `table`: the same name, or else the one table whose name differs
/// only in case (MySQL on Windows and macOS lowercases names). On a case-sensitive server two
/// tables can differ only in case; then there's no telling which is meant, and the table is refused.
fn dest_name(dst_tables: &[String], table: &str) -> Result<Option<String>, String> {
    if dst_tables.iter().any(|t| t == table) {
        return Ok(Some(table.to_string()));
    }
    let similar: Vec<&String> = dst_tables.iter().filter(|t| t.eq_ignore_ascii_case(table)).collect();
    match similar.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some((*one).clone())),
        many => Err(format!(
            "The destination has several tables named like it ({}), so it isn't clear which one to write.",
            many.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
        )),
    }
}

async fn prepare(src: &Side<'_>, dst: &Side<'_>, tables: &[String], create_missing: bool) -> Result<Vec<Prepared>, String> {
    let src_tables = table_names(src.session, src.database).await?;
    let dst_tables = table_names(dst.session, dst.database).await?;
    let mut out = Vec::with_capacity(tables.len());
    for table in tables {
        let (dst_name, ambiguous) = match dest_name(&dst_tables, table) {
            Ok(name) => (name, None),
            Err(reason) => (None, Some(reason)),
        };
        let analysis = if let Some(reason) = ambiguous {
            Err(reason)
        } else if !src_tables.iter().any(|t| t == table) {
            Err(format!("{table} isn't in the source database."))
        } else {
            let sc = load_columns(src.session, src.database, table).await?;
            match &dst_name {
                Some(name) => {
                    let dc = load_columns(dst.session, dst.database, name).await?;
                    analyze(table, &sc, Some(&dc))
                }
                None if create_missing => analyze(table, &sc, None),
                None => Err("It doesn't exist in the destination. Turn on \"Create missing tables\" to create it.".into()),
            }
        };
        out.push(Prepared {
            table: table.clone(),
            dst_table: dst_name.clone().unwrap_or_else(|| table.clone()),
            analysis,
            dst_exists: dst_name.is_some(),
        });
    }
    Ok(out)
}

fn sqls(family: Family, src: &Side<'_>, dst: &Side<'_>, p: &Prepared, a: &Analysis) -> (TableSql, TableSql) {
    let ts = TableSql::new(family, src.database, &p.table, &a.cols, a.key_len);
    let td = TableSql::new(family, dst.database, &p.dst_table, a.dst_cols.as_deref().unwrap_or(&a.cols), a.key_len);
    (ts, td)
}

/// The dry run: per table, what a sync would insert, update and delete, with a few examples.
/// Nothing is written.
pub async fn plan(src: Side<'_>, dst: Side<'_>, tables: &[String], create_missing: bool, ctl: &Ctl<'_>) -> Result<Vec<TablePlan>, String> {
    let family = check_pair(&src, &dst)?;
    let prepared = prepare(&src, &dst, tables, create_missing).await?;
    let mut s = Link::open(src.session, false).await?;
    let mut d = match Link::open(dst.session, false).await {
        Ok(d) => d,
        Err(e) => {
            let _ = s.close(false).await;
            return Err(e);
        }
    };
    let total = prepared.len();
    let mut out = Vec::with_capacity(total);
    let mut result = Ok(());
    for (i, mut p) in prepared.into_iter().enumerate() {
        if ctl.cancel.load(Atomic::SeqCst) {
            result = Err("Cancelled.".to_string());
            break;
        }
        let a = match std::mem::replace(&mut p.analysis, Err(String::new())) {
            Ok(a) => a,
            Err(reason) => {
                out.push(TablePlan {
                    dest_table: p.dst_table,
                    table: p.table,
                    status: Status::Refused,
                    reason: Some(reason),
                    warnings: vec![],
                    keys: vec![],
                    counts: Counts::default(),
                    big_delete: false,
                    exact: false,
                    samples: Samples::default(),
                });
                continue;
            }
        };
        let (ts, td) = sqls(family, &src, &dst, &p, &a);
        let names: Vec<String> = a.cols.iter().map(|c| c.name.clone()).collect();
        let missing = !p.dst_exists;
        let mut exact = false;
        let mut diff = diff_table(&mut s, &mut d, &ts, &td, missing, false, false, &p.table, &names, ctl, (i + 1, total)).await;
        if matches!(diff, Err(Fail::Order)) {
            exact = true;
            diff = diff_table(&mut s, &mut d, &ts, &td, missing, true, false, &p.table, &names, ctl, (i + 1, total)).await;
        }
        let keys = names[..a.key_len].to_vec();
        match diff {
            Ok(diff) => out.push(TablePlan {
                dest_table: p.dst_table.clone(),
                table: p.table,
                status: if missing { Status::Create } else { Status::Sync },
                reason: None,
                warnings: a.warnings,
                keys,
                big_delete: diff.counts.big_delete(),
                counts: diff.counts,
                exact,
                samples: diff.samples,
            }),
            Err(Fail::Msg(m)) if m == "Cancelled." => {
                result = Err(m);
                break;
            }
            Err(f) => out.push(TablePlan {
                dest_table: p.dst_table.clone(),
                table: p.table.clone(),
                status: Status::Refused,
                reason: Some(match f {
                    Fail::Msg(m) => m,
                    Fail::Order => format!("The rows of {} can't be read in one consistent key order.", p.table),
                }),
                warnings: a.warnings,
                keys,
                counts: Counts::default(),
                big_delete: false,
                exact,
                samples: Samples::default(),
            }),
        }
    }
    let _ = s.close(false).await;
    let _ = d.close(false).await;
    result.map(|_| out)
}

// ---------- apply ----------

/// Apply a plan's tables in one transaction on the destination, re-reading both sides rather than
/// trusting the plan. Any error, a cancel, or more deletes than the plan showed rolls everything
/// back. MySQL can't roll back CREATE TABLE, so missing tables are created before the transaction.
pub async fn apply(src: Side<'_>, dst: Side<'_>, tables: &[ApplyTable], opts: &ApplyOptions, ctl: &Ctl<'_>) -> Result<Vec<TableResult>, String> {
    let family = check_pair(&src, &dst)?;
    let names: Vec<String> = tables.iter().map(|t| t.table.clone()).collect();
    let prepared = prepare(&src, &dst, &names, opts.create_missing).await?;
    for p in &prepared {
        if let Err(reason) = &p.analysis {
            return Err(format!("{} can't be synced any more: {reason} Nothing was changed; plan again.", p.table));
        }
    }
    // Definitions of the tables to create, read before any connection of the run is held.
    let mut ddl: HashMap<String, String> = HashMap::new();
    for p in prepared.iter().filter(|p| !p.dst_exists) {
        ddl.insert(p.table.clone(), meta::ddl(src.session, src.database, ObjectKind::Table, &p.table).await?);
    }

    let mut s = Link::open(src.session, false).await?;
    let mut d = match Link::open(dst.session, true).await {
        Ok(d) => d,
        Err(e) => {
            let _ = s.close(false).await;
            return Err(e);
        }
    };
    let mut created: Vec<String> = Vec::new();
    let result = apply_in(family, &src, &dst, &mut s, &mut d, &prepared, tables, &ddl, &mut created, opts, ctl).await;
    let _ = s.close(false).await;
    match result {
        Ok(results) => {
            // Foreign keys aren't checked on the writer, so a commit doesn't fail on one.
            d.close(true).await.map_err(|e| format!("Nothing was changed: the destination refused to commit: {e}."))?;
            Ok(results)
        }
        Err(e) => {
            let _ = d.close(false).await;
            let kept = if family == Family::Mysql && !created.is_empty() {
                format!(" The tables created before the transaction stay (empty): {}.", created.join(", "))
            } else {
                String::new()
            };
            Err(if e == "Cancelled." {
                format!("Cancelled. Nothing was changed.{kept}")
            } else {
                format!("{e} Nothing was changed: everything was rolled back.{kept}")
            })
        }
    }
}

async fn create_table(d: &mut Link, ddl: &HashMap<String, String>, table: &str) -> Result<(), String> {
    let sql = ddl.get(table).cloned().ok_or_else(|| format!("The definition of {table} wasn't read."))?;
    d.batch(sql).await.map_err(|e| format!("Creating {table} in the destination failed: {e}"))
}

#[allow(clippy::too_many_arguments)]
async fn apply_in(
    family: Family,
    src: &Side<'_>,
    dst: &Side<'_>,
    s: &mut Link,
    d: &mut Link,
    prepared: &[Prepared],
    tables: &[ApplyTable],
    ddl: &HashMap<String, String>,
    created: &mut Vec<String>,
    opts: &ApplyOptions,
    ctl: &Ctl<'_>,
) -> Result<Vec<TableResult>, String> {
    if family == Family::Mysql {
        d.batch(format!("USE {}", quote_mysql(dst.database))).await?;
        // DDL commits on its own in MySQL: create before the transaction starts.
        for p in prepared.iter().filter(|p| !p.dst_exists) {
            create_table(d, ddl, &p.table).await?;
            created.push(p.table.clone());
        }
        d.batch("START TRANSACTION".into()).await?;
    } else {
        // Foreign keys are off on this connection (Link::open), so nothing cascades.
        d.batch("BEGIN IMMEDIATE".into()).await?;
        for p in prepared.iter().filter(|p| !p.dst_exists) {
            create_table(d, ddl, &p.table).await?;
            created.push(p.table.clone());
        }
    }

    let total = prepared.len();
    let mut results = Vec::with_capacity(total);
    for (i, (p, t)) in prepared.iter().zip(tables).enumerate() {
        let Ok(a) = &p.analysis else { continue };
        let (ts, td) = sqls(family, src, dst, p, a);
        let names: Vec<String> = a.cols.iter().map(|c| c.name.clone()).collect();
        let at = (i + 1, total);
        d.batch(format!("SAVEPOINT {SAVEPOINT}")).await?;
        let mut diff = diff_table(s, d, &ts, &td, false, t.exact, true, &p.table, &names, ctl, at).await;
        if !t.exact && matches!(diff, Err(Fail::Order)) {
            // Undo this table's writes and read it again in byte order.
            d.batch(format!("ROLLBACK TO SAVEPOINT {SAVEPOINT}")).await?;
            diff = diff_table(s, d, &ts, &td, false, true, true, &p.table, &names, ctl, at).await;
        }
        let diff = match diff {
            Ok(diff) => diff,
            Err(Fail::Msg(m)) => return Err(m),
            Err(Fail::Order) => return Err(format!("The rows of {} can't be read in one consistent key order.", p.table)),
        };
        d.batch(format!("RELEASE SAVEPOINT {SAVEPOINT}")).await?;
        let c = &diff.counts;
        if c.delete > t.planned_deletes {
            return Err(format!(
                "{} would now lose {} rows, more than the {} the plan showed: the data changed since the plan. Plan again.",
                p.table, c.delete, t.planned_deletes
            ));
        }
        if c.big_delete() && !opts.allow_big_deletes {
            return Err(format!("{} would lose {} of its {} rows, and that wasn't confirmed.", p.table, c.delete, c.dest_rows));
        }
        results.push(TableResult { table: p.table.clone(), created: !p.dst_exists, counts: diff.counts });
    }
    if ctl.cancel.load(Atomic::SeqCst) {
        return Err("Cancelled.".into());
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conn::model::Secrets;

    fn scratch() -> std::path::PathBuf {
        // Tests run with TMP/TEMP pointed at a scratch folder.
        std::env::temp_dir().join("tableboat-sync-tests")
    }

    async fn session(path: &std::path::Path, setup: &str) -> SessionHandle {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(path);
        {
            let c = rusqlite::Connection::open(path).unwrap();
            c.execute_batch(setup).unwrap();
        }
        let conn = Connection { engine: Engine::Sqlite, file: Some(path.to_string_lossy().into_owned()), ..Connection::default() };
        let (backend, info, _) = super::super::open(&conn, &Secrets::default(), scratch().join("known_hosts")).await.unwrap();
        SessionHandle { connection: conn, info, backend, meta: Default::default() }
    }

    fn pair_paths(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let id = uuid::Uuid::new_v4();
        (scratch().join(format!("{name}-{id}-src.sqlite")), scratch().join(format!("{name}-{id}-dst.sqlite")))
    }

    fn ctl<'a>(cancel: &'a AtomicBool, progress: &'a (dyn Fn(Progress) + Send + Sync)) -> Ctl<'a> {
        Ctl { cancel, progress, page: 3, page_bytes: PAGE_BYTES }
    }

    fn dump(path: &std::path::Path, sql: &str) -> Vec<Vec<String>> {
        let c = rusqlite::Connection::open(path).unwrap();
        let mut stmt = c.prepare(sql).unwrap();
        let n = stmt.column_count();
        stmt.query_map([], |r| {
            Ok((0..n)
                .map(|i| match r.get_ref(i).unwrap() {
                    rusqlite::types::ValueRef::Null => "NULL".to_string(),
                    rusqlite::types::ValueRef::Integer(x) => format!("i{x}"),
                    rusqlite::types::ValueRef::Real(x) => format!("r{x}"),
                    rusqlite::types::ValueRef::Text(t) => format!("t{}", String::from_utf8_lossy(t)),
                    rusqlite::types::ValueRef::Blob(b) => format!("b{}", hex(b)),
                })
                .collect())
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    fn apply_tables(plan: &[TablePlan]) -> Vec<ApplyTable> {
        plan.iter()
            .filter(|p| p.status != Status::Refused)
            .map(|p| ApplyTable { table: p.table.clone(), exact: p.exact, planned_deletes: p.counts.delete })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mirrors_inserts_updates_deletes() {
        let (ps, pd) = pair_paths("mirror");
        let src = session(
            &ps,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, n REAL);
             INSERT INTO t VALUES (1,'a',1.5),(2,'b',NULL),(3,'c',3),(4,'d',4),(5,'e',5),(7,'g',7),(8,'h',8);",
        )
        .await;
        let dst = session(
            &pd,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, n REAL, extra TEXT DEFAULT 'x');
             INSERT INTO t (id, name, n) VALUES (1,'a',1.5),(2,'B',NULL),(3,'c',NULL),(6,'f',6),(9,'i',9);",
        )
        .await;
        let cancel = AtomicBool::new(false);
        let seen = std::sync::Mutex::new(0usize);
        let progress = |_: Progress| *seen.lock().unwrap() += 1;
        let c = ctl(&cancel, &progress);
        let s = Side { session: &src, database: "main" };
        let d = Side { session: &dst, database: "main" };
        let plan = plan(s, d, &["t".into()], false, &c).await.unwrap();
        let p = &plan[0];
        println!("{p:#?}");
        assert_eq!(p.status, Status::Sync);
        assert_eq!((p.counts.insert, p.counts.update, p.counts.delete, p.counts.unchanged), (4, 2, 2, 1));
        assert_eq!((p.counts.source_rows, p.counts.dest_rows), (7, 5));
        assert!(p.warnings.iter().any(|w| w.contains("extra")));
        assert!(!p.big_delete, "2 of 5 isn't more than half");
        assert!(*seen.lock().unwrap() >= 3, "progress per page");
        let upd = &p.samples.update[0];
        assert_eq!(upd.key, vec![Some("2".to_string())]);
        assert_eq!(upd.values[0].before, Some(Some("B".into())));
        assert_eq!(upd.values[0].after, Some(Some("b".into())));

        let res = apply(s, d, &apply_tables(&plan), &ApplyOptions::default(), &c).await.unwrap();
        assert_eq!((res[0].counts.insert, res[0].counts.update, res[0].counts.delete), (4, 2, 2));
        assert_eq!(dump(&ps, "SELECT id, name, n FROM t ORDER BY id"), dump(&pd, "SELECT id, name, n FROM t ORDER BY id"));
        assert_eq!(dump(&pd, "SELECT DISTINCT extra FROM t"), vec![vec!["tx".to_string()]], "extra column left alone");

        // A second run finds nothing to do.
        let again = super::plan(s, d, &["t".into()], false, &c).await.unwrap();
        assert_eq!(again[0].counts.changes(), 0);
        assert_eq!(again[0].counts.unchanged, 7);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn composite_keys_nulls_text_and_blobs() {
        let (ps, pd) = pair_paths("composite");
        let src = session(
            &ps,
            "CREATE TABLE t (a TEXT, b INTEGER, v, PRIMARY KEY (b, a));
             INSERT INTO t VALUES ('x',1,'0x00FF'),('y',1,x'00ff'),('x',2,NULL),('z',2,'same'),('a',3,1),('b',3,2);",
        )
        .await;
        let dst = session(
            &pd,
            "CREATE TABLE t (a TEXT, b INTEGER, v, PRIMARY KEY (b, a));
             INSERT INTO t VALUES ('x',1,x'00ff'),('y',1,'0x00FF'),('x',2,'not null'),('z',2,'same'),('a',3,'1'),('q',9,1);",
        )
        .await;
        let cancel = AtomicBool::new(false);
        let progress = |_: Progress| {};
        let c = ctl(&cancel, &progress);
        let s = Side { session: &src, database: "main" };
        let d = Side { session: &dst, database: "main" };
        let plan = plan(s, d, &["t".into()], false, &c).await.unwrap();
        let p = &plan[0];
        assert_eq!(p.keys, vec!["b".to_string(), "a".to_string()], "key in primary-key order");
        // text vs blob differ both ways, NULL vs value differs, integer 1 vs text '1' differs.
        assert_eq!((p.counts.insert, p.counts.update, p.counts.delete, p.counts.unchanged), (1, 4, 1, 1));
        apply(s, d, &apply_tables(&plan), &ApplyOptions::default(), &c).await.unwrap();
        let q = "SELECT a, b, v, typeof(v) FROM t ORDER BY b, a";
        assert_eq!(dump(&ps, q), dump(&pd, q), "values and storage classes copied exactly");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refuses_tables_without_primary_key_or_columns() {
        let (ps, pd) = pair_paths("refuse");
        let src = session(
            &ps,
            "CREATE TABLE nopk (a TEXT); CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, b TEXT);
             CREATE TABLE u (id INTEGER PRIMARY KEY); CREATE TABLE fresh (id INTEGER PRIMARY KEY, v TEXT);
             INSERT INTO fresh VALUES (1,'one'),(2,'two');",
        )
        .await;
        let dst = session(
            &pd,
            "CREATE TABLE nopk (a TEXT); CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT);
             CREATE TABLE u (id INTEGER PRIMARY KEY, must TEXT NOT NULL);",
        )
        .await;
        let cancel = AtomicBool::new(false);
        let progress = |_: Progress| {};
        let c = ctl(&cancel, &progress);
        let s = Side { session: &src, database: "main" };
        let d = Side { session: &dst, database: "main" };
        let list: Vec<String> = ["nopk", "t", "u", "fresh"].iter().map(|s| s.to_string()).collect();
        let plan = plan(s, d, &list, false, &c).await.unwrap();
        for p in &plan {
            println!("{}: {:?} {:?}", p.table, p.status, p.reason);
        }
        assert!(plan[0].reason.as_deref().unwrap().contains("no primary key"));
        assert!(plan[1].reason.as_deref().unwrap().contains("no column b"));
        assert!(plan[2].reason.as_deref().unwrap().contains("needs a value"));
        assert!(plan[3].reason.as_deref().unwrap().contains("Create missing tables"));

        // With "create missing tables" the new table is created and filled.
        let plan = super::plan(s, d, &["fresh".into()], true, &c).await.unwrap();
        assert_eq!(plan[0].status, Status::Create);
        assert_eq!(plan[0].counts.insert, 2);
        let res = apply(s, d, &apply_tables(&plan), &ApplyOptions { create_missing: true, ..Default::default() }, &c).await.unwrap();
        assert!(res[0].created);
        assert_eq!(dump(&pd, "SELECT * FROM fresh ORDER BY id").len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn error_rolls_everything_back() {
        let (ps, pd) = pair_paths("rollback");
        let src = session(
            &ps,
            "CREATE TABLE a (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO a VALUES (1,'new'),(2,'new');
             CREATE TABLE b (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO b VALUES (1,'ok'),(2,'way too long'),(3,'ok');",
        )
        .await;
        let dst = session(
            &pd,
            "CREATE TABLE a (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO a VALUES (1,'old'),(3,'old');
             CREATE TABLE b (id INTEGER PRIMARY KEY, v TEXT CHECK (length(v) < 5));",
        )
        .await;
        let cancel = AtomicBool::new(false);
        let progress = |_: Progress| {};
        let c = ctl(&cancel, &progress);
        let s = Side { session: &src, database: "main" };
        let d = Side { session: &dst, database: "main" };
        let list = vec!["a".to_string(), "b".to_string()];
        let plan = plan(s, d, &list, false, &c).await.unwrap();
        let before = dump(&pd, "SELECT * FROM a ORDER BY id");
        let err = apply(s, d, &apply_tables(&plan), &ApplyOptions { allow_big_deletes: true, ..Default::default() }, &c).await.unwrap_err();
        println!("{err}");
        assert!(err.contains("id = 2") && err.contains(" b ") && err.contains("rolled back"), "{err}");
        assert_eq!(dump(&pd, "SELECT * FROM a ORDER BY id"), before, "table a rolled back too");
        assert!(dump(&pd, "SELECT * FROM b").is_empty());

        // Cancelling rolls back as well.
        let cancelled = AtomicBool::new(true);
        let c2 = ctl(&cancelled, &progress);
        let err = apply(s, d, &apply_tables(&plan[..1]), &ApplyOptions { allow_big_deletes: true, ..Default::default() }, &c2).await.unwrap_err();
        assert!(err.starts_with("Cancelled"), "{err}");
        assert_eq!(dump(&pd, "SELECT * FROM a ORDER BY id"), before);
    }

    /// A trigger that rolls back the whole transaction: the failed batch isn't replayed row by row
    /// outside the transaction (each row would be committed on its own).
    #[tokio::test(flavor = "multi_thread")]
    async fn no_replay_after_the_transaction_is_gone() {
        let (ps, pd) = pair_paths("txgone");
        let src = session(
            &ps,
            "CREATE TABLE a (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO a VALUES (1,'new');
             CREATE TABLE b (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO b VALUES (1,'ok'),(2,'ok'),(3,'bad'),(4,'ok');",
        )
        .await;
        let dst = session(
            &pd,
            "CREATE TABLE a (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO a VALUES (1,'old');
             CREATE TABLE b (id INTEGER PRIMARY KEY, v TEXT);
             CREATE TRIGGER no_bad BEFORE INSERT ON b WHEN NEW.v = 'bad' BEGIN SELECT RAISE(ROLLBACK, 'bad row'); END;",
        )
        .await;
        let cancel = AtomicBool::new(false);
        let progress = |_: Progress| {};
        let c = ctl(&cancel, &progress);
        let s = Side { session: &src, database: "main" };
        let d = Side { session: &dst, database: "main" };
        let list = vec!["a".to_string(), "b".to_string()];
        let plan = plan(s, d, &list, false, &c).await.unwrap();
        let err = apply(s, d, &apply_tables(&plan), &ApplyOptions::default(), &c).await.unwrap_err();
        assert!(err.contains("bad row") && err.contains("rolled back"), "{err}");
        assert!(dump(&pd, "SELECT * FROM b").is_empty(), "no row of the failed batch stays");
        assert_eq!(dump(&pd, "SELECT v FROM a"), vec![vec!["told".to_string()]], "earlier table rolled back");
    }

    /// The bundled SQLite enforces foreign keys by default; a sync must not cascade into tables
    /// that weren't selected.
    #[tokio::test(flavor = "multi_thread")]
    async fn sqlite_deletes_dont_cascade() {
        let (ps, pd) = pair_paths("cascade");
        let schema = "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id) ON DELETE CASCADE,
                                  note_id INTEGER REFERENCES customers(id) ON DELETE SET NULL);";
        let src = session(&ps, &format!("{schema} INSERT INTO customers VALUES (1,'a'),(2,'b');")).await;
        let dst = session(
            &pd,
            &format!("{schema} INSERT INTO customers VALUES (1,'a'),(2,'b'),(99,'gone'); INSERT INTO orders VALUES (1,99,99),(2,1,99);"),
        )
        .await;
        let cancel = AtomicBool::new(false);
        let progress = |_: Progress| {};
        let c = ctl(&cancel, &progress);
        let s = Side { session: &src, database: "main" };
        let d = Side { session: &dst, database: "main" };
        let plan = plan(s, d, &["customers".into()], false, &c).await.unwrap();
        assert_eq!(plan[0].counts.delete, 1);
        apply(s, d, &apply_tables(&plan), &ApplyOptions::default(), &c).await.unwrap();
        assert_eq!(dump(&pd, "SELECT id FROM customers ORDER BY id"), vec![vec!["i1".to_string()], vec!["i2".to_string()]]);
        assert_eq!(
            dump(&pd, "SELECT id, customer_id, note_id FROM orders ORDER BY id"),
            vec![vec!["i1".to_string(), "i99".into(), "i99".into()], vec!["i2".to_string(), "i1".into(), "i99".into()]],
            "orders untouched"
        );
    }

    /// Pages sized by bytes: wide rows make pages shrink part-way through a table; the mirror is
    /// still exact.
    #[tokio::test(flavor = "multi_thread")]
    async fn pages_sized_by_bytes() {
        let (ps, pd) = pair_paths("bytes");
        let src = session(
            &ps,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v BLOB);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
             INSERT INTO t SELECT i, CASE WHEN i > 20 THEN zeroblob(5000) ELSE x'01' END FROM n;",
        )
        .await;
        let dst = session(
            &pd,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v BLOB);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 2 FROM n WHERE i < 400)
             INSERT INTO t SELECT i, x'02' FROM n;",
        )
        .await;
        let cancel = AtomicBool::new(false);
        let pages = std::sync::Mutex::new(0usize);
        let progress = |_: Progress| *pages.lock().unwrap() += 1;
        let c = Ctl { cancel: &cancel, progress: &progress, page: 2_000, page_bytes: 20_000 };
        let s = Side { session: &src, database: "main" };
        let d = Side { session: &dst, database: "main" };
        let plan = plan(s, d, &["t".into()], false, &c).await.unwrap();
        let p = &plan[0];
        assert_eq!(p.status, Status::Sync, "{:?}", p.reason);
        assert_eq!((p.counts.source_rows, p.counts.dest_rows), (300, 201));
        assert!(*pages.lock().unwrap() > 40, "about 4 wide rows per page");
        apply(s, d, &apply_tables(&plan), &ApplyOptions { allow_big_deletes: true, ..Default::default() }, &c).await.unwrap();
        let q = "SELECT id, hex(v) FROM t ORDER BY id";
        assert_eq!(dump(&ps, q), dump(&pd, q));
    }

    #[test]
    fn page_limits() {
        assert_eq!(page_limit(2_000, PAGE_BYTES, 0, 0), FIRST_PAGE, "small first page");
        assert_eq!(page_limit(3, PAGE_BYTES, 0, 0), 3);
        assert_eq!(page_limit(2_000, PAGE_BYTES, 100, 16), 64, "grows 4x at most");
        assert_eq!(page_limit(2_000, PAGE_BYTES, 100, 1_024), 2_000);
        assert_eq!(page_limit(2_000, 8 << 20, 2 << 20, 2_000), 4, "2 MB rows: 4 per page");
        assert_eq!(page_limit(2_000, 8 << 20, 64 << 20, 4), 1, "one huge row at a time");
    }

    #[test]
    fn generated_columns() {
        assert!(mysql_generated("virtual generated"));
        assert!(mysql_generated("STORED GENERATED"));
        assert!(mysql_generated("persistent"));
        assert!(mysql_generated("VIRTUAL"));
        assert!(!mysql_generated("DEFAULT_GENERATED"));
        assert!(!mysql_generated("DEFAULT_GENERATED on update CURRENT_TIMESTAMP"));
        assert!(!mysql_generated("auto_increment"));
        assert!(!mysql_generated(""));
    }

    #[test]
    fn destination_table_names() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(dest_name(&names(&["Orders", "orders"]), "orders"), Ok(Some("orders".into())), "exact match first");
        assert_eq!(dest_name(&names(&["orders", "Orders"]), "Orders"), Ok(Some("Orders".into())));
        assert_eq!(dest_name(&names(&["orders"]), "Orders"), Ok(Some("orders".into())), "lowercased server");
        assert_eq!(dest_name(&names(&["users"]), "orders"), Ok(None));
        assert!(dest_name(&names(&["Orders", "ORDERS"]), "orders").unwrap_err().contains("several"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn guards_big_deletes_and_stale_plans() {
        let (ps, pd) = pair_paths("guard");
        let src = session(&ps, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1,'a');").await;
        let dst = session(&pd, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1,'a'),(2,'b'),(3,'c');").await;
        let cancel = AtomicBool::new(false);
        let progress = |_: Progress| {};
        let c = ctl(&cancel, &progress);
        let s = Side { session: &src, database: "main" };
        let d = Side { session: &dst, database: "main" };
        let plan = plan(s, d, &["t".into()], false, &c).await.unwrap();
        assert!(plan[0].big_delete);
        let err = apply(s, d, &apply_tables(&plan), &ApplyOptions::default(), &c).await.unwrap_err();
        assert!(err.contains("wasn't confirmed"), "{err}");
        // More deletes than planned: refused.
        let mut stale = apply_tables(&plan);
        stale[0].planned_deletes = 1;
        let err = apply(s, d, &stale, &ApplyOptions { allow_big_deletes: true, ..Default::default() }, &c).await.unwrap_err();
        assert!(err.contains("Plan again"), "{err}");
        assert_eq!(dump(&pd, "SELECT count(*) FROM t"), vec![vec!["i3".to_string()]]);
        apply(s, d, &apply_tables(&plan), &ApplyOptions { allow_big_deletes: true, ..Default::default() }, &c).await.unwrap();
        assert_eq!(dump(&pd, "SELECT count(*) FROM t"), vec![vec!["i1".to_string()]]);
    }

    /// A NOCASE key is returned in an order that isn't byte order: the table is read again byte-wise.
    #[tokio::test(flavor = "multi_thread")]
    async fn falls_back_to_byte_order() {
        let (ps, pd) = pair_paths("order");
        let src = session(
            &ps,
            "CREATE TABLE t (k TEXT COLLATE NOCASE PRIMARY KEY, v INTEGER);
             INSERT INTO t VALUES ('a',1),('B',2),('c',3),('D',4),('e',5),('F',6),('g',7);",
        )
        .await;
        let dst = session(
            &pd,
            "CREATE TABLE t (k TEXT COLLATE NOCASE PRIMARY KEY, v INTEGER);
             INSERT INTO t VALUES ('a',1),('c',30),('D',4),('h',8);",
        )
        .await;
        let cancel = AtomicBool::new(false);
        let progress = |_: Progress| {};
        let c = ctl(&cancel, &progress);
        let s = Side { session: &src, database: "main" };
        let d = Side { session: &dst, database: "main" };
        let plan = plan(s, d, &["t".into()], false, &c).await.unwrap();
        assert!(plan[0].exact);
        assert_eq!((plan[0].counts.insert, plan[0].counts.update, plan[0].counts.delete, plan[0].counts.unchanged), (4, 1, 1, 2));
        let mut tables = apply_tables(&plan);
        tables[0].exact = false; // apply finds out by itself too
        apply(s, d, &tables, &ApplyOptions::default(), &c).await.unwrap();
        let q = "SELECT k, v FROM t ORDER BY k COLLATE BINARY";
        assert_eq!(dump(&ps, q), dump(&pd, q));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refuses_same_database_and_other_engines() {
        let (ps, _) = pair_paths("same");
        let a = session(&ps, "CREATE TABLE t (id INTEGER PRIMARY KEY);").await;
        let conn = a.connection.clone();
        let (backend, info, _) = super::super::open(&conn, &Secrets::default(), scratch().join("known_hosts")).await.unwrap();
        let b = SessionHandle { connection: conn, info, backend, meta: Default::default() };
        let err = check_pair(&Side { session: &a, database: "main" }, &Side { session: &b, database: "main" }).unwrap_err();
        assert!(err.contains("same database"), "{err}");
        let err = check_pair(&Side { session: &a, database: "other" }, &Side { session: &b, database: "main" }).unwrap_err();
        assert!(err.contains("main database"), "{err}");
    }

    #[test]
    fn local_or_remote() {
        let mut c = Connection { engine: Engine::Mysql, host: "127.0.0.1".into(), port: Some(3307), ..Connection::default() };
        assert!(!is_local(&c), "localhost alone may be a tunnel or proxy to production");
        c.tag = Some("development".into());
        assert!(!is_local(&c));
        c.tag = Some("Local".into());
        assert!(is_local(&c), "tagged Local");
        c.host = "localhost".into();
        assert!(is_local(&c));
        c.host = "[::1]".into();
        assert!(is_local(&c));
        c.tag = Some("production".into());
        assert!(!is_local(&c), "production tag");
        c.tag = Some("Live-EU".into());
        assert!(!is_local(&c), "a tag containing live");
        c.tag = Some("local".into());
        c.ssh.enabled = true;
        assert!(!is_local(&c), "through SSH");
        c.ssh.enabled = false;
        c.host = "db.example.com".into();
        assert!(!is_local(&c));
        c.host = "192.168.1.10".into();
        assert!(!is_local(&c), "another machine on the network");
        let f = Connection { engine: Engine::Sqlite, file: Some("x.sqlite".into()), ..Connection::default() };
        assert!(is_local(&f));
        let f = Connection { tag: Some("Prod-EU".into()), ..f };
        assert!(!is_local(&f));
    }

    fn planned(status: Status, insert: u64, delete: u64, dest_rows: u64) -> TablePlan {
        let counts = Counts { insert, delete, dest_rows, ..Default::default() };
        TablePlan {
            table: "t".into(),
            dest_table: "t".into(),
            status,
            reason: None,
            warnings: vec![],
            keys: vec!["id".into()],
            big_delete: counts.big_delete(),
            counts,
            exact: false,
            samples: Samples::default(),
        }
    }

    #[test]
    fn safety_rules() {
        let local = Connection { engine: Engine::Sqlite, file: Some("copy.sqlite".into()), ..Connection::default() };
        let prod = Connection { name: "Shop prod".into(), engine: Engine::Mysql, host: "db.example.com".into(), ..Connection::default() };
        let small = vec![planned(Status::Sync, 2, 1, 10)];
        let big = vec![planned(Status::Sync, 0, 10, 10)];
        let same = vec![planned(Status::Sync, 0, 0, 10), planned(Status::Refused, 0, 0, 0)];

        assert_eq!(check_apply(&local, &small, false, None, false, false), Ok(false), "local: no backup unless asked");
        assert_eq!(check_apply(&local, &small, false, None, true, false), Ok(true));
        assert!(check_apply(&local, &same, false, None, false, false).unwrap_err().contains("nothing to apply"));
        assert!(check_apply(&local, &big, false, None, false, false).unwrap_err().contains("Confirm"), "big deletes, even locally");
        assert_eq!(check_apply(&local, &big, false, None, false, true), Ok(false));

        assert!(check_apply(&prod, &small, false, Some("Shop prod"), true, false).unwrap_err().contains("Danger mode"));
        assert!(check_apply(&prod, &small, true, Some("shop prod"), true, false).unwrap_err().contains("Type"), "exact name");
        assert!(check_apply(&prod, &small, true, None, true, false).is_err());
        assert_eq!(check_apply(&prod, &small, true, Some(" Shop prod "), false, false), Ok(true), "remote: always backed up");
        assert!(check_apply(&prod, &big, true, Some("Shop prod"), true, false).is_err());

        assert_eq!(to_apply(&[planned(Status::Create, 0, 0, 0), planned(Status::Sync, 0, 0, 3)]).len(), 1, "unchanged tables skipped");
    }

    #[test]
    fn backup_names_and_sql_mode() {
        assert_eq!(backup_file_name("Shop prod", "shop", 1_793_620_805), "20261102-120005-Shop_prod-shop.sql");
        assert_eq!(backup_file_name("prod: a/b", "...", 0), "19700101-000000-prod__a_b-db.sql");
        assert_eq!(
            writer_sql_mode("ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO"),
            "ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,ERROR_FOR_DIVISION_BY_ZERO,NO_AUTO_VALUE_ON_ZERO"
        );
        assert_eq!(writer_sql_mode(""), "NO_AUTO_VALUE_ON_ZERO");
        assert_eq!(writer_sql_mode("NO_AUTO_VALUE_ON_ZERO"), "NO_AUTO_VALUE_ON_ZERO");
    }

    #[test]
    fn batches_by_rows_and_bytes() {
        let small: Vec<Vec<Val>> = (0..5).map(|i| vec![Val::Int(i)]).collect();
        assert_eq!(batches(&small, 2), vec![0..2, 2..4, 4..5]);
        let wide: Vec<Vec<Val>> = (0..3).map(|_| vec![Val::Text(vec![b'x'; MAX_BYTES / 2])]).collect();
        assert_eq!(batches(&wide, 500), vec![0..1, 1..2, 2..3], "about 1 MB per statement");
        assert!(batches(&[], 10).is_empty());
    }

    #[test]
    fn key_order() {
        use Val::*;
        assert_eq!(cmp_val(&Int(-5), &UInt(u64::MAX)), Ordering::Less);
        assert_eq!(cmp_val(&Int(2), &Double(1.5)), Ordering::Greater);
        assert_eq!(cmp_val(&Null, &Int(i64::MIN)), Ordering::Less);
        assert_eq!(cmp_val(&Int(9), &Text(b"1".to_vec())), Ordering::Less, "numbers before text");
        assert_eq!(cmp_val(&Text(b"z".to_vec()), &Blob(vec![0])), Ordering::Less, "text before blobs");
        assert_eq!(cmp_val(&Text(b"B".to_vec()), &Text(b"a".to_vec())), Ordering::Less, "byte-wise");
        assert_eq!(cmp_val(&Text("é".into()), &Text(b"z".to_vec())), Ordering::Greater);
        assert_eq!(cmp_val(&Time(true, 0, 1, 0, 0, 0), &Time(false, 0, 0, 0, 0, 0)), Ordering::Less);
        assert_eq!(cmp_val(&Date(2024, 1, 2, 0, 0, 0, 0), &Date(2024, 1, 1, 23, 0, 0, 0)), Ordering::Greater);
        assert_eq!(cmp_key(&[Int(1), Text(b"b".to_vec())], &[Int(1), Text(b"a".to_vec())]), Ordering::Greater);
    }

    #[test]
    fn builds_statements() {
        let col = |name: &str, dt: &str, pk: u32| Col {
            name: name.into(),
            type_name: dt.into(),
            data_type: dt.into(),
            nullable: false,
            has_default: false,
            generated: false,
            auto: false,
            pk,
        };
        let cols = key_first(&[col("v", "text", 0), col("name", "varchar", 2), col("id", "int", 1)]);
        let t = TableSql::new(Family::Mysql, "shop", "t`x", &cols, 2);
        assert_eq!(t.from, "`shop`.`t``x`");
        assert_eq!(t.exact, vec!["`id`".to_string(), "CAST(CONVERT(`name` USING utf8mb4) AS BINARY)".to_string()]);
        assert_eq!(
            t.select(false, true, 10),
            "SELECT `id`, `name`, `v` FROM `shop`.`t``x` WHERE `id` >= ? AND ((`id` > ?) OR (`id` = ? AND `name` > ?)) ORDER BY `id`, `name` LIMIT 10"
        );
        assert_eq!(keyset_params(&[Val::Int(1), Val::Text(b"a".to_vec())]).len(), 4);
        assert_eq!(t.update(), "UPDATE `shop`.`t``x` SET `v` = ? WHERE `id` = ? AND `name` = ?");
        assert_eq!(t.delete(2), "DELETE FROM `shop`.`t``x` WHERE (`id` = ? AND `name` = ?) OR (`id` = ? AND `name` = ?)");
        assert_eq!(t.insert(2), "INSERT INTO `shop`.`t``x` (`id`, `name`, `v`) VALUES (?, ?, ?), (?, ?, ?)");
        let s = TableSql::new(Family::Sqlite, "main", "t", &cols[..1], 1);
        assert_eq!(s.select(true, true, 5), "SELECT \"id\" FROM \"main\".\"t\" WHERE \"id\" COLLATE BINARY > ? ORDER BY \"id\" COLLATE BINARY LIMIT 5");
        assert_eq!(s.delete(3), "DELETE FROM \"main\".\"t\" WHERE \"id\" IN (?, ?, ?)");
    }
}
