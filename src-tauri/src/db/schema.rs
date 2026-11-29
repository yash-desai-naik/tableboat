//! A database's structure as one model: tables, columns, keys, foreign keys and indexes.
//! Read by the ER diagram; written (as DDL) by the schema designer.
//!
//! Loading takes a few batch queries per database (information_schema on MySQL/MariaDB,
//! sqlite_master and pragmas on SQLite, sampled documents on MongoDB). `plan` compares the
//! designed model with the loaded one and returns the DDL that turns one into the other;
//! `apply_*` runs it statement by statement and stops at the first error.

use super::meta::{quote_mysql, quote_sqlite};
use super::{Backend, SessionHandle};
use crate::conn::model::Engine;
use mysql_async::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

// ---------- model ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TableKind {
    #[default]
    Table,
    View,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Column {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    /// An SQL expression (`'text'`, `0`, `CURRENT_TIMESTAMP`), or None for no default.
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub primary_key: bool,
    #[serde(default)]
    pub auto_increment: bool,
    #[serde(default)]
    pub comment: Option<String>,
    /// MySQL: clauses kept as they are when the column is re-stated (`ON UPDATE ...`, `COLLATE ...`).
    #[serde(default)]
    pub extra: Option<String>,
    /// Why the designer can't change this column (e.g. a generated column).
    #[serde(default)]
    pub locked: Option<String>,
    /// Designer only: the column's name in the loaded schema; None for a new column.
    #[serde(default)]
    pub original: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    #[serde(default)]
    pub on_delete: String,
    #[serde(default)]
    pub on_update: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Index {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    /// MySQL: FULLTEXT or SPATIAL; None for an ordinary index.
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Table {
    pub name: String,
    #[serde(default)]
    pub kind: TableKind,
    pub columns: Vec<Column>,
    #[serde(default)]
    pub primary_key: Vec<String>,
    #[serde(default)]
    pub foreign_keys: Vec<ForeignKey>,
    #[serde(default)]
    pub indexes: Vec<Index>,
    #[serde(default)]
    pub comment: Option<String>,
    /// SQLite: why the table can't be rebuilt (it has things the model can't re-create), so
    /// changes that need a rebuild are refused.
    #[serde(default)]
    pub rebuild_blocker: Option<String>,
    /// SQLite: the CREATE TRIGGER statements on this table, re-run after a rebuild.
    #[serde(default)]
    pub triggers: Vec<String>,
    /// Why the designer can't change, rename or drop this table (SQLite virtual tables and
    /// the tables they keep their data in).
    #[serde(default)]
    pub locked: Option<String>,
    /// Designer only: the table's name in the loaded schema; None for a new table.
    #[serde(default)]
    pub original: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SchemaModel {
    pub tables: Vec<Table>,
    /// Things worth knowing about how the model was read (e.g. sampled MongoDB fields).
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dialect {
    Mysql,
    Sqlite,
}

// ---------- loading ----------

fn mysql_err(e: mysql_async::Error) -> String {
    match e {
        mysql_async::Error::Server(s) => format!("{} (MySQL error {})", s.message, s.code),
        other => other.to_string(),
    }
}

pub async fn load(session: &SessionHandle, database: &str) -> Result<SchemaModel, String> {
    match &session.backend {
        Backend::Mysql(b) => {
            let maria = session.info.engine == Some(Engine::Mariadb) || session.connection.engine == Engine::Mariadb;
            load_mysql(&b.pool, database, maria).await
        }
        Backend::Sqlite(b) => {
            let b = b.clone();
            let db = database.to_string();
            tokio::task::spawn_blocking(move || {
                let conn = b.conn.lock().map_err(|e| e.to_string())?;
                load_sqlite(&conn, &db)
            })
            .await
            .map_err(|e| e.to_string())?
        }
        Backend::Mongo(b) => load_mongo(b, database).await,
    }
}

/// Collections and the fields found in a few documents of each. MongoDB has no relations.
async fn load_mongo(b: &super::mongo::MongoBackend, database: &str) -> Result<SchemaModel, String> {
    const SAMPLE: i64 = 20;
    let objects = super::mongo::objects(b, database).await?;
    let mut tables = Vec::new();
    for o in objects.into_iter().filter(|o| o.kind == super::meta::ObjectKind::Table || o.kind == super::meta::ObjectKind::View) {
        let fields = super::mongo::sample_fields(b, database, &o.name, SAMPLE).await.unwrap_or_default();
        tables.push(Table {
            kind: if o.kind == super::meta::ObjectKind::View { TableKind::View } else { TableKind::Table },
            primary_key: vec!["_id".into()],
            columns: fields
                .into_iter()
                .map(|f| Column {
                    name: f.name,
                    type_name: f.type_name,
                    nullable: f.nullable,
                    primary_key: f.primary_key,
                    ..Default::default()
                })
                .collect(),
            name: o.name,
            ..Default::default()
        });
    }
    Ok(SchemaModel {
        tables,
        notes: vec![format!("Fields are sampled from up to {SAMPLE} documents per collection. MongoDB has no foreign keys, so no relations are drawn.")],
    })
}

/// MySQL's COLUMN_DEFAULT as an SQL expression. MariaDB already reports an expression
/// (strings quoted, `NULL` for none); MySQL reports the bare value.
fn mysql_default(raw: Option<String>, data_type: &str, extra: &str, maria: bool) -> Option<String> {
    let raw = raw?;
    if maria {
        return if raw.eq_ignore_ascii_case("NULL") { None } else { Some(raw) };
    }
    let lower = raw.to_ascii_lowercase();
    if extra.to_ascii_lowercase().contains("default_generated") {
        if lower.starts_with("current_timestamp") || lower.starts_with("now(") || lower.starts_with("localtimestamp") {
            return Some(raw);
        }
        return Some(format!("({raw})"));
    }
    // MySQL 5.7 doesn't flag DEFAULT_GENERATED: CURRENT_TIMESTAMP on a date-time column is the function.
    if matches!(data_type, "datetime" | "timestamp") && lower.starts_with("current_timestamp") {
        return Some(raw);
    }
    let numeric = matches!(
        data_type,
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "decimal" | "numeric" | "float" | "double" | "real"
    );
    if numeric && raw.parse::<f64>().is_ok() {
        return Some(raw);
    }
    if data_type == "bit" && lower.starts_with("b'") {
        return Some(raw);
    }
    Some(sql_string(&raw))
}

fn sql_string(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
}

/// Whether an SQLite default can be written as is after DEFAULT: a signed number, one quoted
/// string or blob, or a bare word (NULL, TRUE, CURRENT_TIMESTAMP; SQLite reads other bare words as
/// text). Anything else is an expression and needs parentheses.
fn sqlite_default_literal(d: &str) -> bool {
    let d = d.trim();
    let quoted = |s: &str, q: char| -> bool {
        // One quoted token: starts and ends with the quote, inner quotes doubled.
        let Some(inner) = s.strip_prefix(q).and_then(|s| s.strip_suffix(q)) else { return false };
        if s.len() < 2 {
            return false;
        }
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if c == q && chars.next() != Some(q) {
                return false;
            }
        }
        true
    };
    if quoted(d, '\'') || quoted(d, '"') {
        return true;
    }
    if (d.starts_with("x'") || d.starts_with("X'")) && quoted(&d[1..], '\'') {
        return true;
    }
    let unsigned = d.strip_prefix(['+', '-']).unwrap_or(d).trim_start();
    if !unsigned.is_empty() && unsigned.parse::<f64>().is_ok() && unsigned.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '+' || c == '-') {
        // Plain digits only: f64 parsing also takes "inf" and "NaN", which are bare words anyway.
        return true;
    }
    if let Some(hex) = unsigned.strip_prefix("0x").or_else(|| unsigned.strip_prefix("0X")) {
        if !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return true;
        }
    }
    let mut chars = d.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

async fn load_mysql(pool: &mysql_async::Pool, database: &str, maria: bool) -> Result<SchemaModel, String> {
    let mut c = pool.get_conn().await.map_err(mysql_err)?;

    let tables: Vec<(String, String, Option<String>, Option<String>)> = c
        .exec(
            "SELECT TABLE_NAME, TABLE_TYPE, TABLE_COMMENT, TABLE_COLLATION FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME",
            (database,),
        )
        .await
        .map_err(mysql_err)?;
    let mut out: Vec<Table> = Vec::with_capacity(tables.len());
    let mut by_name: HashMap<String, usize> = HashMap::new();
    let mut collation: HashMap<String, String> = HashMap::new();
    for (name, ty, comment, coll) in tables {
        let view = ty.eq_ignore_ascii_case("VIEW");
        if let Some(coll) = coll {
            collation.insert(name.clone(), coll);
        }
        by_name.insert(name.clone(), out.len());
        out.push(Table {
            name,
            kind: if view { TableKind::View } else { TableKind::Table },
            comment: comment.filter(|c| !c.is_empty() && !view),
            ..Default::default()
        });
    }

    type ColRow = (String, String, String, String, Option<String>, String, Option<String>, Option<String>, Option<String>);
    let cols: Vec<ColRow> = c
        .exec(
            "SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, DATA_TYPE, EXTRA, \
             COLUMN_COMMENT, COLLATION_NAME FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME, ORDINAL_POSITION",
            (database,),
        )
        .await
        .map_err(mysql_err)?;
    for (table, name, ty, nullable, default, data_type, extra, comment, coll) in cols {
        let Some(&i) = by_name.get(&table) else { continue };
        let extra = extra.unwrap_or_default();
        let lower_extra = extra.to_ascii_lowercase();
        let generated = lower_extra.contains("virtual generated") || lower_extra.contains("stored generated")
            || lower_extra.contains("persistent generated");
        let mut kept: Vec<String> = Vec::new();
        if let Some(pos) = lower_extra.find("on update ") {
            kept.push(format!("ON UPDATE {}", extra[pos + "on update ".len()..].trim()));
        }
        if let (Some(coll), Some(table_coll)) = (coll.as_ref(), collation.get(&table)) {
            if coll != table_coll {
                kept.push(format!("COLLATE {coll}"));
            }
        }
        let data_type = data_type.to_ascii_lowercase();
        out[i].columns.push(Column {
            default: if generated { None } else { mysql_default(default, &data_type, &extra, maria) },
            name,
            type_name: ty,
            nullable: nullable.eq_ignore_ascii_case("YES"),
            primary_key: false,
            auto_increment: lower_extra.contains("auto_increment"),
            comment: comment.filter(|c| !c.is_empty()),
            extra: (!kept.is_empty()).then(|| kept.join(" ")),
            locked: generated.then(|| "It's a generated column; change it in the SQL editor.".to_string()),
            original: None,
        });
    }

    // Foreign keys within this database (one row per column, in order).
    type FkRow = (String, String, String, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>);
    let fks: Vec<FkRow> = c
        .exec(
            "SELECT k.TABLE_NAME, k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_TABLE_SCHEMA, k.REFERENCED_TABLE_NAME, \
             k.REFERENCED_COLUMN_NAME, r.DELETE_RULE, r.UPDATE_RULE \
             FROM information_schema.KEY_COLUMN_USAGE k \
             JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
               ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME \
             WHERE k.TABLE_SCHEMA = ? AND k.REFERENCED_TABLE_NAME IS NOT NULL \
             ORDER BY k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION",
            (database,),
        )
        .await
        .map_err(mysql_err)?;
    for (table, name, column, ref_schema, ref_table, ref_column, on_delete, on_update) in fks {
        let Some(&i) = by_name.get(&table) else { continue };
        // Keys into another database aren't drawn or edited.
        if ref_schema.as_deref() != Some(database) {
            continue;
        }
        let (Some(ref_table), Some(ref_column)) = (ref_table, ref_column) else { continue };
        let list = &mut out[i].foreign_keys;
        match list.iter_mut().find(|f| f.name == name) {
            Some(f) => {
                f.columns.push(column);
                f.ref_columns.push(ref_column);
            }
            None => list.push(ForeignKey {
                name,
                columns: vec![column],
                ref_table,
                ref_columns: vec![ref_column],
                on_delete: on_delete.unwrap_or_default(),
                on_update: on_update.unwrap_or_default(),
            }),
        }
    }

    let stats: Vec<(String, String, i64, Option<String>, Option<String>)> = c
        .exec(
            "SELECT TABLE_NAME, INDEX_NAME, NON_UNIQUE, COLUMN_NAME, INDEX_TYPE FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX",
            (database,),
        )
        .await
        .map_err(mysql_err)?;
    for (table, name, non_unique, column, index_type) in stats {
        let Some(&i) = by_name.get(&table) else { continue };
        // A functional index part has no column name.
        let column = column.unwrap_or_else(|| "(expression)".into());
        let t = &mut out[i];
        if name == "PRIMARY" {
            t.primary_key.push(column);
            continue;
        }
        let kind = index_type.filter(|k| k.eq_ignore_ascii_case("FULLTEXT") || k.eq_ignore_ascii_case("SPATIAL"));
        match t.indexes.iter_mut().find(|x| x.name == name) {
            Some(x) => x.columns.push(column),
            None => t.indexes.push(Index { name, columns: vec![column], unique: non_unique == 0, kind }),
        }
    }
    for t in &mut out {
        let pk = t.primary_key.clone();
        for col in &mut t.columns {
            col.primary_key = pk.contains(&col.name);
        }
    }
    Ok(SchemaModel { tables: out, notes: vec![] })
}

/// Words of a statement, upper-cased (quoted names count as words too; good enough to spot
/// clauses like CHECK or COLLATE).
fn sql_words(sql: &str) -> Vec<String> {
    sql.to_ascii_uppercase()
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// One database's tables and views (SQLite). Sync, so tests can run it on an in-memory database.
pub fn load_sqlite(conn: &rusqlite::Connection, database: &str) -> Result<SchemaModel, String> {
    let qdb = quote_sqlite(database);
    let e = |e: rusqlite::Error| e.to_string();
    let objects: Vec<(String, String, Option<String>)> = conn
        .prepare(&format!(
            "SELECT type, name, sql FROM {qdb}.sqlite_master WHERE type IN ('table','view') AND name NOT LIKE 'sqlite_%' \
             ORDER BY name COLLATE NOCASE"
        ))
        .map_err(e)?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    let triggers: Vec<(String, Option<String>)> = conn
        .prepare(&format!("SELECT tbl_name, sql FROM {qdb}.sqlite_master WHERE type = 'trigger'"))
        .map_err(e)?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    // Virtual tables (FTS5, R*Tree...) and the "shadow" tables they keep their data in. Their
    // structure belongs to the module, so the designer leaves them alone. table_list needs
    // SQLite 3.37; without it, virtual tables are still spotted by their CREATE statement.
    let special: HashMap<String, String> = conn
        .prepare(&format!("PRAGMA {qdb}.table_list"))
        .and_then(|mut s| {
            s.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, ty)| ty == "virtual" || ty == "shadow")
        .collect();

    let mut tables = Vec::with_capacity(objects.len());
    for (ty, name, sql) in objects {
        let view = ty == "view";
        let qname = quote_sqlite(&name);
        let words = sql.as_deref().map(sql_words).unwrap_or_default();
        let virtual_table = special.get(&name).is_some_and(|t| t == "virtual")
            || words.windows(2).take(1).any(|w| w[0] == "CREATE" && w[1] == "VIRTUAL");
        let locked = if virtual_table {
            Some("It's a virtual table; its module decides its structure. Change it in the SQL editor.".to_string())
        } else if special.get(&name).is_some_and(|t| t == "shadow") {
            Some("SQLite keeps a virtual table's data in it; it changes with that table.".to_string())
        } else {
            None
        };
        let mut blockers: Vec<&str> = Vec::new();
        if words.iter().any(|w| w == "CHECK") {
            blockers.push("CHECK constraints");
        }
        if words.iter().any(|w| w == "COLLATE") {
            blockers.push("COLLATE clauses");
        }
        if words.iter().any(|w| w == "GENERATED") {
            blockers.push("generated columns");
        }
        if words.windows(2).any(|w| w[0] == "WITHOUT" && w[1] == "ROWID") {
            blockers.push("WITHOUT ROWID");
        }
        if words.last().is_some_and(|w| w == "STRICT") {
            blockers.push("STRICT typing");
        }
        // Foreign-key and constraint clauses the model doesn't hold (a rebuild would drop them).
        if words.windows(2).any(|w| w[1] == "DEFERRABLE" && w[0] != "NOT")
            || words.first().is_some_and(|w| w == "DEFERRABLE")
        {
            blockers.push("deferrable foreign keys");
        }
        if words.windows(2).any(|w| w[0] == "MATCH" && matches!(w[1].as_str(), "SIMPLE" | "FULL" | "PARTIAL" | "NONE")) {
            blockers.push("MATCH clauses");
        }
        if words.windows(2).any(|w| w[0] == "ON" && w[1] == "CONFLICT") {
            blockers.push("ON CONFLICT clauses");
        }
        let autoincrement = words.iter().any(|w| w == "AUTOINCREMENT");

        // Columns: cid, name, type, notnull, dflt_value, pk, hidden.
        let mut pk: Vec<(i64, String)> = Vec::new();
        let mut columns = Vec::new();
        type XinfoRow = (String, String, i64, Option<String>, i64, i64);
        let read_columns = || -> rusqlite::Result<Vec<XinfoRow>> {
            let mut stmt = conn.prepare(&format!("PRAGMA {qdb}.table_xinfo({qname})"))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(1)?, r.get::<_, Option<String>>(2)?.unwrap_or_default(), r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
                .collect::<Result<_, _>>()?;
            Ok(rows)
        };
        let rows = match read_columns() {
            Ok(rows) => rows,
            // A virtual table whose module isn't loaded here can't be read; show it without columns.
            Err(_) if locked.is_some() => Vec::new(),
            Err(err) => return Err(err.to_string()),
        };
        for (cname, ctype, notnull, dflt, cpk, hidden) in rows {
            if hidden == 1 {
                continue;
            }
            let generated = hidden == 2 || hidden == 3;
            if cpk > 0 {
                pk.push((cpk, cname.clone()));
            }
            columns.push(Column {
                name: cname,
                nullable: notnull == 0,
                default: dflt,
                primary_key: cpk > 0,
                auto_increment: false,
                locked: generated.then(|| "It's a generated column; change it in the SQL editor.".to_string()),
                type_name: ctype,
                ..Default::default()
            });
        }
        pk.sort();
        let primary_key: Vec<String> = pk.into_iter().map(|(_, n)| n).collect();
        if autoincrement && primary_key.len() == 1 {
            if let Some(c) = columns.iter_mut().find(|c| c.name == primary_key[0]) {
                c.auto_increment = true;
            }
        }

        let mut foreign_keys: Vec<ForeignKey> = Vec::new();
        let mut indexes: Vec<Index> = Vec::new();
        if !view && !virtual_table {
            // id, seq, table, from, to, on_update, on_delete, match
            let mut stmt = conn.prepare(&format!("PRAGMA {qdb}.foreign_key_list({qname})")).map_err(e)?;
            let rows: Vec<(i64, String, String, Option<String>, String, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
                .map_err(e)?
                .collect::<Result<_, _>>()
                .map_err(e)?;
            let mut ids: Vec<i64> = Vec::new();
            for (id, ref_table, from, to, on_update, on_delete) in rows {
                // The pragma lists the newest key first; keep the order they were written in.
                let pos = match ids.iter().position(|&x| x == id) {
                    Some(p) => p,
                    None => {
                        ids.push(id);
                        foreign_keys.push(ForeignKey {
                            name: String::new(),
                            columns: vec![],
                            ref_table,
                            ref_columns: vec![],
                            on_delete,
                            on_update,
                        });
                        ids.len() - 1
                    }
                };
                foreign_keys[pos].columns.push(from);
                // `to` is NULL when the key points at the other table's primary key; filled in below.
                foreign_keys[pos].ref_columns.push(to.unwrap_or_default());
            }
            let order: Vec<usize> = {
                let mut o: Vec<usize> = (0..ids.len()).collect();
                o.sort_by_key(|&i| std::cmp::Reverse(ids[i]));
                o
            };
            foreign_keys = order.into_iter().map(|i| foreign_keys[i].clone()).collect();

            // seq, name, unique, origin, partial
            let mut stmt = conn.prepare(&format!("PRAGMA {qdb}.index_list({qname})")).map_err(e)?;
            let list: Vec<(String, bool, String, bool)> = stmt
                .query_map([], |r| Ok((r.get(1)?, r.get::<_, i64>(2)? != 0, r.get(3)?, r.get::<_, i64>(4)? != 0)))
                .map_err(e)?
                .collect::<Result<_, _>>()
                .map_err(e)?;
            for (iname, unique, origin, partial) in list {
                match origin.as_str() {
                    "pk" => continue,
                    "u" => {
                        if !blockers.contains(&"UNIQUE constraints") {
                            blockers.push("UNIQUE constraints");
                        }
                        continue;
                    }
                    _ => {}
                }
                // seqno, cid, name, desc, coll, key (key = 0 rows are the rowid and the like).
                let mut stmt = conn.prepare(&format!("PRAGMA {qdb}.index_xinfo({})", quote_sqlite(&iname))).map_err(e)?;
                let parts: Vec<(Option<String>, bool, Option<String>)> = stmt
                    .query_map([], |r| Ok((r.get(2)?, r.get::<_, i64>(3)? != 0, r.get(4)?, r.get::<_, i64>(5)? != 0)))
                    .map_err(e)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(e)?
                    .into_iter()
                    .filter(|p| p.3)
                    .map(|(name, desc, coll, _)| (name, desc, coll))
                    .collect();
                if partial || parts.iter().any(|p| p.0.is_none()) {
                    if !blockers.contains(&"partial or expression indexes") {
                        blockers.push("partial or expression indexes");
                    }
                }
                // The model keeps only column names: a DESC or COLLATE part would be lost.
                let special = parts.iter().any(|(_, desc, coll)| *desc || coll.as_deref().is_some_and(|c| !c.eq_ignore_ascii_case("BINARY")));
                if special && !blockers.contains(&"indexes with DESC or COLLATE columns") {
                    blockers.push("indexes with DESC or COLLATE columns");
                }
                let cols: Vec<Option<String>> = parts.into_iter().map(|p| p.0).collect();
                indexes.push(Index {
                    name: iname,
                    columns: cols.into_iter().map(|c| c.unwrap_or_else(|| "(expression)".into())).collect(),
                    unique,
                    kind: None,
                });
            }
            indexes.sort_by(|a, b| a.name.cmp(&b.name));
        }

        tables.push(Table {
            kind: if view { TableKind::View } else { TableKind::Table },
            triggers: if view {
                vec![]
            } else {
                triggers.iter().filter(|(t, _)| t == &name).filter_map(|(_, s)| s.clone()).collect()
            },
            rebuild_blocker: (!blockers.is_empty()).then(|| blockers.join(", ")),
            name,
            columns,
            primary_key,
            foreign_keys,
            indexes,
            comment: None,
            locked,
            original: None,
        });
    }

    // Keys written as `REFERENCES t` point at t's primary key; SQLite keys have no names.
    let pks: HashMap<String, Vec<String>> = tables.iter().map(|t| (t.name.to_lowercase(), t.primary_key.clone())).collect();
    // SQLite names are case-insensitive, so a key may spell its table and columns differently
    // from how they were declared (`REFERENCES Users(ID)`). Use the declared spelling, so the
    // rest of the model can compare names exactly.
    let spelling: HashMap<String, (String, HashMap<String, String>)> = tables
        .iter()
        .map(|t| {
            let cols = t.columns.iter().map(|c| (c.name.to_lowercase(), c.name.clone())).collect();
            (t.name.to_lowercase(), (t.name.clone(), cols))
        })
        .collect();
    let respell = |cols: &HashMap<String, String>, list: &mut Vec<String>| {
        for c in list.iter_mut() {
            if let Some(real) = cols.get(&c.to_lowercase()) {
                *c = real.clone();
            }
        }
    };
    for t in &mut tables {
        if let Some((_, own)) = spelling.get(&t.name.to_lowercase()) {
            for fk in &mut t.foreign_keys {
                respell(own, &mut fk.columns);
            }
        }
        for fk in &mut t.foreign_keys {
            if let Some((real, cols)) = spelling.get(&fk.ref_table.to_lowercase()) {
                fk.ref_table = real.clone();
                respell(cols, &mut fk.ref_columns);
            }
        }
    }
    for t in &mut tables {
        let tname = t.name.clone();
        for (i, fk) in t.foreign_keys.iter_mut().enumerate() {
            if fk.ref_columns.iter().any(String::is_empty) {
                if let Some(pk) = pks.get(&fk.ref_table.to_lowercase()) {
                    if pk.len() == fk.columns.len() {
                        fk.ref_columns = pk.clone();
                    }
                }
            }
            fk.name = format!("{}_fk{}", tname, i + 1);
        }
    }
    Ok(SchemaModel { tables, notes: vec![] })
}

// ---------- DDL plan ----------

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    /// Run in this order.
    pub statements: Vec<String>,
    /// Things to know before applying (data loss, non-transactional DDL).
    pub warnings: Vec<String>,
    /// Changes that can't be made (or a model that isn't valid). Apply is refused while any exist.
    pub errors: Vec<String>,
}

fn norm_action(a: &str) -> String {
    let a = a.trim().to_ascii_uppercase();
    if a.is_empty() || a == "NO ACTION" || a == "RESTRICT" {
        // MySQL reports RESTRICT and NO ACTION for the same default behaviour.
        "NO ACTION".into()
    } else {
        a
    }
}

/// Column order: of the kept columns (given by their old positions, in new order), those
/// outside the longest increasing run are the ones that moved.
fn moved_columns(old_positions: &[usize]) -> HashSet<usize> {
    // Longest increasing subsequence, O(n²) (tables have tens of columns).
    let n = old_positions.len();
    if n == 0 {
        return HashSet::new();
    }
    let mut len = vec![1usize; n];
    let mut prev = vec![usize::MAX; n];
    for i in 0..n {
        for j in 0..i {
            if old_positions[j] < old_positions[i] && len[j] + 1 > len[i] {
                len[i] = len[j] + 1;
                prev[i] = j;
            }
        }
    }
    let mut best = (0..n).max_by_key(|&i| len[i]).unwrap_or(0);
    let mut keep = HashSet::new();
    loop {
        keep.insert(best);
        if prev[best] == usize::MAX {
            break;
        }
        best = prev[best];
    }
    (0..n).filter(|i| !keep.contains(i)).collect()
}

struct Planner<'a> {
    dialect: Dialect,
    database: &'a str,
    before: HashMap<&'a str, &'a Table>,
    /// Old table name → new name, for tables kept.
    table_renames: HashMap<String, String>,
    /// (old table, old column) → new column name.
    column_renames: HashMap<(String, String), String>,
    plan: Plan,
}

impl<'a> Planner<'a> {
    fn q(&self, ident: &str) -> String {
        match self.dialect {
            Dialect::Mysql => quote_mysql(ident),
            Dialect::Sqlite => quote_sqlite(ident),
        }
    }

    /// A table name qualified with the database (MySQL always; SQLite unless it's "main").
    fn t(&self, name: &str) -> String {
        match self.dialect {
            Dialect::Sqlite if self.database.is_empty() || self.database == "main" => quote_sqlite(name),
            _ => format!("{}.{}", self.q(self.database), self.q(name)),
        }
    }

    fn cols(&self, list: &[String]) -> String {
        list.iter().map(|c| self.q(c)).collect::<Vec<_>>().join(", ")
    }

    /// A loaded foreign key, with this plan's renames applied, for comparing with a designed one.
    fn renamed_fk(&self, table_old: &str, fk: &ForeignKey) -> ForeignKey {
        let ref_new = self.table_renames.get(&fk.ref_table).cloned().unwrap_or_else(|| fk.ref_table.clone());
        let col = |t: &str, c: &String| self.column_renames.get(&(t.to_string(), c.clone())).cloned().unwrap_or_else(|| c.clone());
        ForeignKey {
            name: fk.name.clone(),
            columns: fk.columns.iter().map(|c| col(table_old, c)).collect(),
            ref_table: ref_new,
            ref_columns: fk.ref_columns.iter().map(|c| col(&fk.ref_table, c)).collect(),
            on_delete: norm_action(&fk.on_delete),
            on_update: norm_action(&fk.on_update),
        }
    }

    fn same_fk(&self, a: &ForeignKey, b: &ForeignKey) -> bool {
        let names = self.dialect == Dialect::Sqlite || a.name == b.name;
        names
            && a.columns == b.columns
            && a.ref_table == b.ref_table
            && a.ref_columns == b.ref_columns
            && norm_action(&a.on_delete) == norm_action(&b.on_delete)
            && norm_action(&a.on_update) == norm_action(&b.on_update)
    }

    fn renamed_index(&self, table_old: &str, ix: &Index) -> Index {
        Index {
            columns: ix
                .columns
                .iter()
                .map(|c| self.column_renames.get(&(table_old.to_string(), c.clone())).cloned().unwrap_or_else(|| c.clone()))
                .collect(),
            ..ix.clone()
        }
    }

    fn fk_clause(&self, fk: &ForeignKey) -> String {
        let mut s = String::new();
        if self.dialect == Dialect::Mysql && !fk.name.is_empty() {
            s.push_str(&format!("CONSTRAINT {} ", self.q(&fk.name)));
        }
        let target = match self.dialect {
            Dialect::Mysql => self.t(&fk.ref_table),
            // SQLite references can't name a schema.
            Dialect::Sqlite => self.q(&fk.ref_table),
        };
        s.push_str(&format!("FOREIGN KEY ({}) REFERENCES {} ({})", self.cols(&fk.columns), target, self.cols(&fk.ref_columns)));
        let del = norm_action(&fk.on_delete);
        let upd = norm_action(&fk.on_update);
        if del != "NO ACTION" {
            s.push_str(&format!(" ON DELETE {del}"));
        }
        if upd != "NO ACTION" {
            s.push_str(&format!(" ON UPDATE {upd}"));
        }
        s
    }

    fn column_def(&self, c: &Column, inline_pk: bool) -> String {
        let mut s = self.q(&c.name);
        // SQLite allows a column without a type (`CREATE TABLE kv(key, value)`).
        if !c.type_name.trim().is_empty() {
            s.push(' ');
            s.push_str(c.type_name.trim());
        }
        if inline_pk {
            s.push_str(" PRIMARY KEY");
            if c.auto_increment {
                s.push_str(" AUTOINCREMENT");
            }
            if !c.nullable {
                s.push_str(" NOT NULL");
            }
            return s;
        }
        if !c.nullable {
            s.push_str(" NOT NULL");
        } else if self.dialect == Dialect::Mysql {
            s.push_str(" NULL");
        }
        if let Some(d) = c.default.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
            // SQLite reports `DEFAULT (datetime('now'))` as `datetime('now')`, and only accepts an
            // expression in parentheses.
            if self.dialect == Dialect::Sqlite && !sqlite_default_literal(d) {
                s.push_str(&format!(" DEFAULT ({d})"));
            } else {
                s.push_str(&format!(" DEFAULT {d}"));
            }
        }
        if self.dialect == Dialect::Mysql {
            if let Some(x) = c.extra.as_deref().filter(|x| !x.is_empty()) {
                s.push(' ');
                s.push_str(x);
            }
            if c.auto_increment {
                s.push_str(" AUTO_INCREMENT");
            }
            if let Some(cm) = c.comment.as_deref().filter(|x| !x.is_empty()) {
                s.push_str(&format!(" COMMENT {}", sql_string(cm)));
            }
        }
        s
    }

    /// SQLite: the single INTEGER primary key column written inline (needed for AUTOINCREMENT).
    fn sqlite_inline_pk<'t>(&self, t: &'t Table) -> Option<&'t Column> {
        if self.dialect != Dialect::Sqlite || t.primary_key.len() != 1 {
            return None;
        }
        t.columns.iter().find(|c| c.name == t.primary_key[0] && c.auto_increment)
    }

    /// The body of CREATE TABLE: columns, primary key, (MySQL) indexes, (SQLite) foreign keys.
    fn create_body(&self, t: &Table, with_fks: bool) -> String {
        let inline = self.sqlite_inline_pk(t).map(|c| c.name.clone());
        let mut parts: Vec<String> = t.columns.iter().map(|c| self.column_def(c, inline.as_deref() == Some(c.name.as_str()))).collect();
        if inline.is_none() && !t.primary_key.is_empty() {
            parts.push(format!("PRIMARY KEY ({})", self.cols(&t.primary_key)));
        }
        if self.dialect == Dialect::Mysql {
            for ix in &t.indexes {
                let kind = match (&ix.kind, ix.unique) {
                    (Some(k), _) => format!("{} KEY", k.to_ascii_uppercase()),
                    (None, true) => "UNIQUE KEY".into(),
                    (None, false) => "KEY".into(),
                };
                parts.push(format!("{kind} {} ({})", self.q(&ix.name), self.cols(&ix.columns)));
            }
        }
        if with_fks {
            for fk in &t.foreign_keys {
                parts.push(self.fk_clause(fk));
            }
        }
        format!("(\n  {}\n)", parts.join(",\n  "))
    }

    fn create_index(&self, table: &str, ix: &Index) -> String {
        let kind = match (&ix.kind, ix.unique) {
            (Some(k), _) if self.dialect == Dialect::Mysql => format!("{} ", k.to_ascii_uppercase()),
            (_, true) => "UNIQUE ".into(),
            _ => String::new(),
        };
        match self.dialect {
            Dialect::Mysql => format!("CREATE {kind}INDEX {} ON {} ({})", self.q(&ix.name), self.t(table), self.cols(&ix.columns)),
            Dialect::Sqlite => format!("CREATE {kind}INDEX {} ON {} ({})", self.t(&ix.name), self.q(table), self.cols(&ix.columns)),
        }
    }

    /// The designed table is its loaded table, untouched.
    fn untouched(&self, t: &Table) -> bool {
        let Some(old) = t.original.as_deref().and_then(|o| self.before.get(o)) else { return false };
        if old.name != t.name {
            return false;
        }
        let mut plain = t.clone();
        plain.original = None;
        for c in &mut plain.columns {
            c.original = None;
        }
        &plain == *old
    }

    /// Checks the tables that are new or changed. Tables left as loaded aren't judged: the
    /// database accepted them, even when they look odd to the designer (typeless SQLite columns,
    /// names that differ only in case).
    fn validate(&mut self, after: &SchemaModel) {
        // Table names: MySQL compares them as the server's file system does, so only SQLite
        // (always case-insensitive) is checked without case.
        let fold = |s: &str| if self.dialect == Dialect::Sqlite { s.to_lowercase() } else { s.to_string() };
        let mut by_name: HashMap<String, Vec<&Table>> = HashMap::new();
        for t in after.tables.iter().filter(|t| t.kind == TableKind::Table) {
            by_name.entry(fold(t.name.trim())).or_default().push(t);
        }
        let find_table = |name: &str| -> Option<&Table> {
            after.tables.iter().find(|t| t.name == name).or_else(|| after.tables.iter().find(|t| t.name.eq_ignore_ascii_case(name)))
        };
        // Column names are case-insensitive in both MySQL and SQLite.
        let has_col = |t: &Table, c: &str| t.columns.iter().any(|x| x.name.eq_ignore_ascii_case(c));
        let mut errors: Vec<String> = Vec::new();
        for t in after.tables.iter().filter(|t| t.kind == TableKind::Table) {
            if self.untouched(t) {
                continue;
            }
            let tn = t.name.trim();
            if tn.is_empty() {
                errors.push("A table has no name.".into());
                continue;
            }
            if by_name.get(&fold(tn)).is_some_and(|same| same.len() > 1) && !errors.iter().any(|e| e == &format!("There are two tables named {tn}.")) {
                errors.push(format!("There are two tables named {tn}."));
            }
            if t.columns.is_empty() {
                errors.push(format!("Table {tn} has no columns."));
            }
            let mut cols = HashSet::new();
            for c in &t.columns {
                if c.name.trim().is_empty() {
                    errors.push(format!("Table {tn} has a column without a name."));
                } else if !cols.insert(c.name.to_lowercase()) {
                    errors.push(format!("Table {tn} has two columns named {}.", c.name));
                }
                if c.type_name.trim().is_empty() && self.dialect == Dialect::Mysql {
                    errors.push(format!("Column {tn}.{} has no type.", c.name));
                }
                if c.auto_increment {
                    match self.dialect {
                        Dialect::Sqlite if !(t.primary_key.len() == 1 && t.primary_key[0] == c.name && c.type_name.trim().eq_ignore_ascii_case("INTEGER")) => {
                            errors.push(format!(
                                "In SQLite only a single INTEGER primary key can auto-increment ({tn}.{}).",
                                c.name
                            ));
                        }
                        Dialect::Mysql if !t.primary_key.contains(&c.name) && !t.indexes.iter().any(|i| i.columns.first() == Some(&c.name)) => {
                            errors.push(format!("MySQL needs an auto-increment column to be a key ({tn}.{}).", c.name));
                        }
                        _ => {}
                    }
                }
            }
            for k in &t.primary_key {
                if !has_col(t, k) {
                    errors.push(format!("The primary key of {tn} names a missing column {k}."));
                }
            }
            for ix in &t.indexes {
                if ix.name.trim().is_empty() || ix.columns.is_empty() {
                    errors.push(format!("An index on {tn} needs a name and at least one column."));
                }
                for c in &ix.columns {
                    if c != "(expression)" && !has_col(t, c) {
                        errors.push(format!("Index {} on {tn} names a missing column {c}.", ix.name));
                    }
                }
            }
            for fk in &t.foreign_keys {
                if fk.columns.is_empty() || fk.columns.len() != fk.ref_columns.len() {
                    errors.push(format!("Foreign key {} on {tn} needs the same number of columns on both sides.", fk.name));
                    continue;
                }
                for c in &fk.columns {
                    if !has_col(t, c) {
                        errors.push(format!("Foreign key {} on {tn} names a missing column {c}.", fk.name));
                    }
                }
                match find_table(&fk.ref_table) {
                    None => errors.push(format!("Foreign key {} on {tn} points at a missing table {}.", fk.name, fk.ref_table)),
                    Some(rt) => {
                        for c in &fk.ref_columns {
                            if !has_col(rt, c) {
                                errors.push(format!(
                                    "Foreign key {} on {tn} points at a missing column {}.{c}.",
                                    fk.name, fk.ref_table
                                ));
                            }
                        }
                    }
                }
            }
        }
        self.plan.errors.extend(errors);
    }
}

/// The DDL that turns `before` (as loaded) into `after` (as designed). Designed tables and
/// columns carry `original` (their loaded name) so renames are told apart from drop + add.
/// Views are left alone.
pub fn plan(dialect: Dialect, database: &str, before: &SchemaModel, after: &SchemaModel) -> Plan {
    let before_map: HashMap<&str, &Table> =
        before.tables.iter().filter(|t| t.kind == TableKind::Table).map(|t| (t.name.as_str(), t)).collect();
    let mut p = Planner {
        dialect,
        database,
        before: before_map,
        table_renames: HashMap::new(),
        column_renames: HashMap::new(),
        plan: Plan::default(),
    };
    p.validate(after);

    // Pair designed tables with loaded ones.
    struct Pair<'x> {
        old: &'x Table,
        new: &'x Table,
    }
    let mut pairs: Vec<Pair> = Vec::new();
    let mut created: Vec<&Table> = Vec::new();
    let mut kept_old: HashSet<&str> = HashSet::new();
    for t in after.tables.iter().filter(|t| t.kind == TableKind::Table) {
        match t.original.as_deref().and_then(|o| p.before.get(o).copied()) {
            Some(old) if kept_old.insert(old.name.as_str()) => pairs.push(Pair { old, new: t }),
            _ => created.push(t),
        }
    }
    let mut dropped: Vec<&Table> = before
        .tables
        .iter()
        .filter(|t| t.kind == TableKind::Table && !kept_old.contains(t.name.as_str()))
        .collect();
    dropped.sort_by(|a, b| a.name.cmp(&b.name));

    for pair in &pairs {
        if pair.old.name != pair.new.name {
            p.table_renames.insert(pair.old.name.clone(), pair.new.name.clone());
        }
        for c in &pair.new.columns {
            if let Some(o) = c.original.as_deref() {
                if o != c.name && pair.old.columns.iter().any(|x| x.name == o) {
                    p.column_renames.insert((pair.old.name.clone(), o.to_string()), c.name.clone());
                }
            }
        }
    }

    // Per kept table: what changed.
    struct Diff<'x> {
        old: &'x Table,
        new: &'x Table,
        dropped_cols: Vec<&'x Column>,
        /// Designed columns paired with their loaded one (None = new).
        cols: Vec<(&'x Column, Option<&'x Column>)>,
        moved: HashSet<usize>,
        pk_changed: bool,
        fks_removed: Vec<&'x ForeignKey>,
        fks_added: Vec<&'x ForeignKey>,
        ix_removed: Vec<&'x Index>,
        ix_added: Vec<&'x Index>,
    }
    let mut diffs: Vec<Diff> = Vec::new();
    for pair in &pairs {
        let (old, new) = (pair.old, pair.new);
        let mut used: HashSet<&str> = HashSet::new();
        let cols: Vec<(&Column, Option<&Column>)> = new
            .columns
            .iter()
            .map(|c| {
                let o = c
                    .original
                    .as_deref()
                    .and_then(|o| old.columns.iter().find(|x| x.name == o))
                    .filter(|x| used.insert(x.name.as_str()));
                (c, o)
            })
            .collect();
        let dropped_cols: Vec<&Column> = old.columns.iter().filter(|c| !used.contains(c.name.as_str())).collect();
        let kept_idx: Vec<usize> = cols.iter().enumerate().filter(|(_, (_, o))| o.is_some()).map(|(i, _)| i).collect();
        let positions: Vec<usize> = kept_idx
            .iter()
            .map(|&i| old.columns.iter().position(|x| Some(x) == cols[i].1).unwrap_or(0))
            .collect();
        let moved: HashSet<usize> = moved_columns(&positions).into_iter().map(|k| kept_idx[k]).collect();
        let old_pk: Vec<String> = old
            .primary_key
            .iter()
            .map(|c| p.column_renames.get(&(old.name.clone(), c.clone())).cloned().unwrap_or_else(|| c.clone()))
            .collect();
        let pk_changed = old_pk != new.primary_key;

        let old_fks: Vec<ForeignKey> = old.foreign_keys.iter().map(|f| p.renamed_fk(&old.name, f)).collect();
        let fks_removed: Vec<&ForeignKey> = old
            .foreign_keys
            .iter()
            .zip(&old_fks)
            .filter(|(_, rf)| !new.foreign_keys.iter().any(|n| p.same_fk(rf, n)))
            .map(|(f, _)| f)
            .collect();
        let fks_added: Vec<&ForeignKey> =
            new.foreign_keys.iter().filter(|n| !old_fks.iter().any(|rf| p.same_fk(rf, n))).collect();
        let old_ix: Vec<Index> = old.indexes.iter().map(|i| p.renamed_index(&old.name, i)).collect();
        let ix_removed: Vec<&Index> =
            old.indexes.iter().zip(&old_ix).filter(|(_, ri)| !new.indexes.contains(ri)).map(|(i, _)| i).collect();
        let ix_added: Vec<&Index> = new.indexes.iter().filter(|n| !old_ix.contains(n)).collect();
        diffs.push(Diff { old, new, dropped_cols, cols, moved, pk_changed, fks_removed, fks_added, ix_removed, ix_added });
    }

    let def_changed = |a: &Column, b: &Column| -> bool {
        a.type_name.trim() != b.type_name.trim()
            || a.nullable != b.nullable
            || a.default.as_deref().map(str::trim).filter(|d| !d.is_empty()) != b.default.as_deref().map(str::trim).filter(|d| !d.is_empty())
            || a.auto_increment != b.auto_increment
            || a.primary_key != b.primary_key
            || a.extra != b.extra
            || (dialect == Dialect::Mysql && a.comment.as_deref().unwrap_or("") != b.comment.as_deref().unwrap_or(""))
    };

    for d in &diffs {
        for (i, (c, o)) in d.cols.iter().enumerate() {
            if let Some((o, reason)) = o.and_then(|o| o.locked.as_deref().map(|r| (o, r))) {
                if def_changed(c, o) || (dialect == Dialect::Mysql && (c.name != o.name || d.moved.contains(&i))) {
                    p.plan.errors.push(format!("Column {}.{} can't be changed here. {reason}", d.new.name, o.name));
                }
            }
        }
        if let Some(reason) = &d.old.locked {
            if !p.untouched(d.new) {
                p.plan.errors.push(format!("Table {} can't be changed here. {reason}", d.old.name));
            }
        }
        for c in &d.dropped_cols {
            p.plan.warnings.push(format!("Dropping column {}.{} deletes its data.", d.old.name, c.name));
        }
        if dialect == Dialect::Mysql {
            // Without strict mode MySQL silently cuts values that don't fit and turns NULLs into
            // 0 or ''. Apply runs in strict mode, so these fail instead, but say so up front.
            for (c, o) in &d.cols {
                let Some(o) = o else { continue };
                if !c.type_name.trim().eq_ignore_ascii_case(o.type_name.trim()) {
                    p.plan.warnings.push(format!(
                        "Changing {}.{} from {} to {} can cut or convert existing values (outside strict mode, quietly). Apply runs it in strict mode, so values that don't fit make it fail instead.",
                        d.new.name,
                        c.name,
                        o.type_name.trim(),
                        c.type_name.trim()
                    ));
                }
                if o.nullable && !c.nullable {
                    p.plan.warnings.push(format!(
                        "Making {}.{} NOT NULL turns existing NULLs into 0 or '' outside strict mode. Apply runs it in strict mode, so it fails instead if any row has NULL.",
                        d.new.name, c.name
                    ));
                }
            }
        }
    }
    for t in &dropped {
        if let Some(reason) = &t.locked {
            p.plan.errors.push(format!("Table {} can't be dropped here. {reason}", t.name));
        }
        p.plan.warnings.push(format!("Dropping table {} deletes all of its rows.", t.name));
    }

    let s = &mut Vec::<String>::new();
    match dialect {
        Dialect::Mysql => {
            // 1. Foreign keys that go away or change, before anything they depend on.
            for d in &diffs {
                for fk in &d.fks_removed {
                    s.push(format!("ALTER TABLE {} DROP FOREIGN KEY {}", p.t(&d.old.name), p.q(&fk.name)));
                }
            }
            // 2. Indexes that go away or change.
            for d in &diffs {
                for ix in &d.ix_removed {
                    s.push(format!("ALTER TABLE {} DROP INDEX {}", p.t(&d.old.name), p.q(&ix.name)));
                }
            }
            // 3. Dropped tables, in one statement so keys between them don't get in the way.
            if !dropped.is_empty() {
                s.push(format!("DROP TABLE {}", dropped.iter().map(|t| p.t(&t.name)).collect::<Vec<_>>().join(", ")));
            }
            // 4. Renamed tables.
            let renames: Vec<String> = diffs
                .iter()
                .filter(|d| d.old.name != d.new.name)
                .map(|d| format!("{} TO {}", p.t(&d.old.name), p.t(&d.new.name)))
                .collect();
            if !renames.is_empty() {
                s.push(format!("RENAME TABLE {}", renames.join(", ")));
            }
            // 5. Columns and primary keys, one ALTER TABLE per table.
            for d in &diffs {
                let mut clauses: Vec<String> = Vec::new();
                for c in &d.dropped_cols {
                    clauses.push(format!("DROP COLUMN {}", p.q(&c.name)));
                }
                if d.pk_changed && !d.old.primary_key.is_empty() {
                    clauses.push("DROP PRIMARY KEY".into());
                }
                for (i, (c, o)) in d.cols.iter().enumerate() {
                    let pos = if i == 0 { " FIRST".to_string() } else { format!(" AFTER {}", p.q(&d.cols[i - 1].0.name)) };
                    match o {
                        None => clauses.push(format!("ADD COLUMN {}{pos}", p.column_def(c, false))),
                        Some(o) => {
                            let moved = d.moved.contains(&i);
                            if c.name != o.name || moved || def_changed(c, o) {
                                let pos = if moved { pos } else { String::new() };
                                clauses.push(format!("CHANGE COLUMN {} {}{pos}", p.q(&o.name), p.column_def(c, false)));
                            }
                        }
                    }
                }
                if d.pk_changed && !d.new.primary_key.is_empty() {
                    clauses.push(format!("ADD PRIMARY KEY ({})", p.cols(&d.new.primary_key)));
                }
                if !clauses.is_empty() {
                    s.push(format!("ALTER TABLE {}\n  {}", p.t(&d.new.name), clauses.join(",\n  ")));
                }
            }
            // 6. New tables (their foreign keys come last, once every table exists).
            for t in &created {
                s.push(format!("CREATE TABLE {} {}", p.t(&t.name), p.create_body(t, false)));
            }
            // 7. New or changed indexes.
            for d in &diffs {
                for ix in &d.ix_added {
                    s.push(p.create_index(&d.new.name, ix));
                }
            }
            // 8. New or changed foreign keys.
            for d in &diffs {
                for fk in &d.fks_added {
                    s.push(format!("ALTER TABLE {} ADD {}", p.t(&d.new.name), p.fk_clause(fk)));
                }
            }
            for t in &created {
                for fk in &t.foreign_keys {
                    s.push(format!("ALTER TABLE {} ADD {}", p.t(&t.name), p.fk_clause(fk)));
                }
            }
            if !s.is_empty() {
                p.plan.warnings.push(
                    "MySQL commits each DDL statement on its own: if one fails, the statements before it stay applied.".into(),
                );
            }
        }
        Dialect::Sqlite => {
            // Which kept tables need the 12-step rebuild (create new, copy, drop, rename)?
            let mut rebuild: Vec<bool> = Vec::new();
            for d in &diffs {
                let mut needs: Vec<&str> = Vec::new();
                if !d.dropped_cols.is_empty() {
                    needs.push("dropping columns");
                }
                if !d.moved.is_empty() {
                    needs.push("reordering columns");
                }
                if d.pk_changed {
                    needs.push("changing the primary key");
                }
                if !d.fks_removed.is_empty() || !d.fks_added.is_empty() {
                    needs.push("changing foreign keys");
                }
                if d.cols.iter().any(|(c, o)| o.is_some_and(|o| def_changed(c, o))) {
                    needs.push("changing column types, NULL or defaults");
                }
                // New columns can be added in place only at the end, nullable or with a default.
                let last_kept = d.cols.iter().rposition(|(_, o)| o.is_some());
                let simple_adds = d.cols.iter().enumerate().filter(|(_, (_, o))| o.is_none()).all(|(i, (c, _))| {
                    last_kept.is_none_or(|k| i > k)
                        && !c.primary_key
                        && !c.auto_increment
                        && (c.nullable || c.default.as_deref().is_some_and(|x| !x.trim().is_empty()))
                });
                if !simple_adds {
                    needs.push("adding a column that isn't nullable (without a default), is a key, or isn't last");
                }
                let r = !needs.is_empty();
                if r {
                    if let Some(blocker) = &d.old.rebuild_blocker {
                        p.plan.errors.push(format!(
                            "Table {} can't be changed this way ({}): SQLite would need to rebuild it, and the rebuild would lose its {blocker}. Make this change in the SQL editor.",
                            d.old.name,
                            needs.join(", ")
                        ));
                    }
                    // The triggers are re-created from their loaded text, which still names the old
                    // table and columns: a rename in the same run would break them.
                    let renamed = d.old.name != d.new.name || d.cols.iter().any(|(c, o)| o.is_some_and(|o| o.name != c.name));
                    if !d.old.triggers.is_empty() && renamed {
                        p.plan.errors.push(format!(
                            "Table {} has triggers and needs a rebuild: apply the rename on its own first, then the other changes.",
                            d.new.name
                        ));
                    }
                    p.plan.warnings.push(format!(
                        "Table {} is rebuilt (new table, copy rows, drop the old one, rename) inside one transaction.",
                        d.new.name
                    ));
                }
                rebuild.push(r);
            }

            let mut body: Vec<String> = Vec::new();
            // Indexes that go away or change (a rebuilt table loses all of them anyway).
            for (d, &r) in diffs.iter().zip(&rebuild) {
                if !r {
                    for ix in &d.ix_removed {
                        body.push(format!("DROP INDEX {}", p.t(&ix.name)));
                    }
                }
            }
            for t in &dropped {
                body.push(format!("DROP TABLE {}", p.t(&t.name)));
            }
            // Renames first, with ALTER TABLE, so SQLite also updates references to them.
            for d in &diffs {
                if d.old.name != d.new.name {
                    body.push(format!("ALTER TABLE {} RENAME TO {}", p.t(&d.old.name), p.q(&d.new.name)));
                }
            }
            for d in &diffs {
                for (c, o) in &d.cols {
                    if let Some(o) = o {
                        if o.name != c.name {
                            body.push(format!("ALTER TABLE {} RENAME COLUMN {} TO {}", p.t(&d.new.name), p.q(&o.name), p.q(&c.name)));
                        }
                    }
                }
            }
            for (d, &r) in diffs.iter().zip(&rebuild) {
                if !r {
                    for (c, o) in &d.cols {
                        if o.is_none() {
                            body.push(format!("ALTER TABLE {} ADD COLUMN {}", p.t(&d.new.name), p.column_def(c, false)));
                        }
                    }
                }
            }
            if rebuild.iter().any(|&r| r) {
                // Keeps views and triggers that name the table from blocking the final rename.
                body.push("PRAGMA legacy_alter_table = ON".into());
                for (d, &r) in diffs.iter().zip(&rebuild) {
                    if !r {
                        continue;
                    }
                    let t = d.new;
                    let tmp = format!("_tb_new_{}", t.name);
                    body.push(format!("CREATE TABLE {} {}", p.t(&tmp), p.create_body(t, true)));
                    let kept: Vec<&Column> = d.cols.iter().filter(|(_, o)| o.is_some()).map(|(c, _)| *c).collect();
                    if !kept.is_empty() {
                        let mut names = kept.iter().map(|c| p.q(&c.name)).collect::<Vec<_>>().join(", ");
                        // Without an INTEGER PRIMARY KEY the copy would number the rows again,
                        // breaking whatever points at a rowid (FTS content_rowid, apps): copy it.
                        let alias = t.primary_key.len() == 1
                            && t.columns.iter().any(|c| c.name == t.primary_key[0] && c.type_name.trim().eq_ignore_ascii_case("INTEGER"));
                        let rowid_taken = d.old.columns.iter().chain(&t.columns).any(|c| {
                            let n = c.name.to_ascii_lowercase();
                            n == "rowid" || n == "oid" || n == "_rowid_"
                        });
                        if !alias && !rowid_taken {
                            names = format!("rowid, {names}");
                        }
                        body.push(format!("INSERT INTO {} ({names}) SELECT {names} FROM {}", p.t(&tmp), p.t(&t.name)));
                    }
                    body.push(format!("DROP TABLE {}", p.t(&t.name)));
                    body.push(format!("ALTER TABLE {} RENAME TO {}", p.t(&tmp), p.q(&t.name)));
                    for ix in &t.indexes {
                        body.push(p.create_index(&t.name, ix));
                    }
                    for trig in &d.old.triggers {
                        body.push(trig.trim().trim_end_matches(';').to_string());
                    }
                }
                body.push("PRAGMA legacy_alter_table = OFF".into());
            }
            for t in &created {
                body.push(format!("CREATE TABLE {} {}", p.t(&t.name), p.create_body(t, true)));
                for ix in &t.indexes {
                    body.push(p.create_index(&t.name, ix));
                }
            }
            for (d, &r) in diffs.iter().zip(&rebuild) {
                if !r {
                    for ix in &d.ix_added {
                        body.push(p.create_index(&d.new.name, ix));
                    }
                }
            }
            if !body.is_empty() {
                s.push("PRAGMA foreign_keys = OFF".into());
                s.push("BEGIN".into());
                s.extend(body);
                s.push(format!("PRAGMA {}.foreign_key_check", quote_sqlite(if database.is_empty() { "main" } else { database })));
                s.push("COMMIT".into());
                s.push("PRAGMA foreign_keys = ON".into());
            }
        }
    }
    p.plan.statements = std::mem::take(s);
    p.plan
}

// ---------- apply ----------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Failure {
    /// 0-based position in the statement list.
    pub index: usize,
    pub statement: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyResult {
    /// Statements that ran without an error.
    pub executed: usize,
    pub failed: Option<Failure>,
    /// SQLite: the whole script was rolled back after the failure.
    pub rolled_back: bool,
}

fn is_fk_check(stmt: &str) -> bool {
    let l = stmt.trim().to_ascii_lowercase();
    l.starts_with("pragma") && l.contains("foreign_key_check")
}

/// Run a plan's statements on SQLite. On a failure the open transaction is rolled back; the
/// connection's foreign_keys and legacy_alter_table settings are put back either way.
pub fn apply_sqlite(conn: &rusqlite::Connection, statements: &[String]) -> Result<ApplyResult, String> {
    if !conn.is_autocommit() {
        return Err("A transaction is open on this connection (from the SQL editor). Commit or roll it back first.".into());
    }
    let fk_before: i64 = conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).map_err(|e| e.to_string())?;
    let legacy_before: i64 = conn.query_row("PRAGMA legacy_alter_table", [], |r| r.get(0)).map_err(|e| e.to_string())?;
    let fk_rows = |stmt: &str| -> Result<Vec<(String, Option<i64>, String)>, String> {
        let mut q = conn.prepare(stmt).map_err(|e| e.to_string())?;
        let rows = q
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        Ok(rows)
    };
    // Rows that already break a foreign key (files written by programs that leave SQLite's
    // foreign_keys off often have some) don't count against this change: only new ones do.
    let baseline = match statements.iter().find(|s| is_fk_check(s)) {
        Some(check) => fk_rows(check)?.len(),
        None => 0,
    };
    let mut executed = 0;
    let mut failed = None;
    for (i, stmt) in statements.iter().enumerate() {
        let result: Result<(), String> = if is_fk_check(stmt) {
            fk_rows(stmt).and_then(|rows| {
                if rows.len() <= baseline {
                    return Ok(());
                }
                let mut tables: Vec<String> = rows.iter().map(|(t, _, parent)| format!("{t} → {parent}")).collect();
                tables.dedup();
                Err(format!(
                    "{} row(s) would break foreign keys ({} before this change; {}). Nothing was changed.",
                    rows.len(),
                    baseline,
                    tables.into_iter().take(5).collect::<Vec<_>>().join(", ")
                ))
            })
        } else {
            conn.execute_batch(stmt).map_err(|e| e.to_string())
        };
        match result {
            Ok(()) => executed += 1,
            Err(error) => {
                failed = Some(Failure { index: i, statement: stmt.clone(), error });
                break;
            }
        }
    }
    let mut rolled_back = false;
    if failed.is_some() && !conn.is_autocommit() {
        rolled_back = conn.execute_batch("ROLLBACK").is_ok();
    }
    let _ = conn.execute_batch(&format!("PRAGMA foreign_keys = {fk_before}; PRAGMA legacy_alter_table = {legacy_before};"));
    Ok(ApplyResult { executed, failed, rolled_back })
}

/// What Apply is asked to do: the design, the structure it was planned against, and the
/// statements the user confirmed.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyRequest {
    pub database: String,
    pub before: SchemaModel,
    pub after: SchemaModel,
    pub statements: Vec<String>,
}

/// Re-checks a request against the structure as it is now: refused if the database changed
/// since the plan was made (SQL run in another tab, another designer tab, another program), if
/// the design has problems, or if planning again wouldn't give the confirmed statements.
fn recheck(dialect: Dialect, current: &SchemaModel, req: &ApplyRequest) -> Result<(), String> {
    if current != &req.before {
        return Err(format!(
            "The structure of {} changed since the designer read it (for example, SQL run in another tab). Nothing was changed. Reload the designer (Ctrl+R) and check the changes again.",
            req.database
        ));
    }
    let fresh = plan(dialect, &req.database, current, &req.after);
    if !fresh.errors.is_empty() {
        return Err(format!("The design has problems; nothing was changed. {}", fresh.errors.join(" ")));
    }
    if fresh.statements != req.statements {
        return Err("The SQL to run no longer matches the design. Nothing was changed; review the changes and apply again.".into());
    }
    Ok(())
}

/// SQLite: re-read, re-check and run under one hold of the connection, so nothing else can
/// change the file in between.
pub fn apply_sqlite_checked(conn: &rusqlite::Connection, req: &ApplyRequest) -> Result<ApplyResult, String> {
    let current = load_sqlite(conn, &req.database)?;
    recheck(Dialect::Sqlite, &current, req)?;
    apply_sqlite(conn, &req.statements)
}

/// Run a confirmed plan, after checking it still fits the database as it is now.
pub async fn apply(session: &SessionHandle, req: ApplyRequest) -> Result<ApplyResult, String> {
    let result = match &session.backend {
        Backend::Mongo(_) => return Err("The schema designer isn't available for MongoDB.".into()),
        Backend::Sqlite(b) => {
            if b.read_only {
                return Err("This SQLite file is open read-only.".into());
            }
            let b = b.clone();
            tokio::task::spawn_blocking(move || {
                let conn = b.conn.lock().map_err(|e| e.to_string())?;
                apply_sqlite_checked(&conn, &req)
            })
            .await
            .map_err(|e| e.to_string())??
        }
        Backend::Mysql(b) => {
            let maria = session.info.engine == Some(Engine::Mariadb) || session.connection.engine == Engine::Mariadb;
            let current = load_mysql(&b.pool, &req.database, maria).await?;
            recheck(Dialect::Mysql, &current, &req)?;
            apply_mysql(&b.pool, &req.statements).await?
        }
    };
    // Tables changed: the sidebar's cached lists are stale.
    super::meta::clear(session).await;
    Ok(result)
}

/// MySQL: run the statements in strict mode, so a type change that would cut values or a NOT
/// NULL over NULLs fails instead of quietly changing data. The connection goes back to the pool
/// the SQL tabs use, so its sql_mode is put back afterwards (or the connection is closed).
async fn apply_mysql(pool: &mysql_async::Pool, statements: &[String]) -> Result<ApplyResult, String> {
    let mut c = pool.get_conn().await.map_err(mysql_err)?;
    let mode: Option<String> = c.query_first("SELECT @@SESSION.sql_mode").await.map_err(mysql_err)?;
    c.query_drop("SET SESSION sql_mode = TRIM(BOTH ',' FROM CONCAT(@@SESSION.sql_mode, ',STRICT_ALL_TABLES'))")
        .await
        .map_err(mysql_err)?;
    let mut executed = 0;
    let mut failed = None;
    for (i, stmt) in statements.iter().enumerate() {
        match c.query_drop(stmt.as_str()).await {
            Ok(()) => executed += 1,
            Err(e) => {
                failed = Some(Failure { index: i, statement: stmt.clone(), error: mysql_err(e) });
                break;
            }
        }
    }
    if c.exec_drop("SET SESSION sql_mode = ?", (mode.unwrap_or_default(),)).await.is_err() {
        let _ = c.disconnect().await;
    }
    Ok(ApplyResult { executed, failed, rolled_back: false })
}

pub fn dialect_of(session: &SessionHandle) -> Option<Dialect> {
    match session.backend {
        Backend::Mysql(_) => Some(Dialect::Mysql),
        Backend::Sqlite(_) => Some(Dialect::Sqlite),
        Backend::Mongo(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ty: &str) -> Column {
        Column { name: name.into(), type_name: ty.into(), nullable: true, original: Some(name.into()), ..Default::default() }
    }

    /// The designer's starting point: every table and column remembers its loaded name.
    fn designed(m: &SchemaModel) -> SchemaModel {
        let mut d = m.clone();
        for t in &mut d.tables {
            t.original = Some(t.name.clone());
            for c in &mut t.columns {
                c.original = Some(c.name.clone());
            }
        }
        d
    }

    fn table<'a>(m: &'a mut SchemaModel, name: &str) -> &'a mut Table {
        m.tables.iter_mut().find(|t| t.name == name).unwrap()
    }

    fn mysql_model() -> SchemaModel {
        let mut id = col("id", "int(11)");
        id.nullable = false;
        id.primary_key = true;
        id.auto_increment = true;
        let users = Table {
            name: "users".into(),
            columns: vec![id.clone(), col("email", "varchar(255)"), col("name", "varchar(100)")],
            primary_key: vec!["id".into()],
            indexes: vec![Index { name: "email_uq".into(), columns: vec!["email".into()], unique: true, kind: None }],
            ..Default::default()
        };
        let orders = Table {
            name: "orders".into(),
            columns: vec![id, col("user_id", "int(11)"), col("total", "decimal(10,2)")],
            primary_key: vec!["id".into()],
            foreign_keys: vec![ForeignKey {
                name: "orders_user".into(),
                columns: vec!["user_id".into()],
                ref_table: "users".into(),
                ref_columns: vec!["id".into()],
                on_delete: "CASCADE".into(),
                on_update: "RESTRICT".into(),
            }],
            ..Default::default()
        };
        let mut m = SchemaModel { tables: vec![orders, users], notes: vec![] };
        for t in &mut m.tables {
            t.original = None;
            for c in &mut t.columns {
                c.original = None;
            }
        }
        m
    }

    #[test]
    fn unchanged_model_plans_nothing() {
        let m = mysql_model();
        let p = plan(Dialect::Mysql, "shop", &m, &designed(&m));
        assert!(p.statements.is_empty(), "{:?}", p.statements);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
    }

    #[test]
    fn mysql_add_rename_drop_and_keys() {
        let m = mysql_model();
        let mut d = designed(&m);
        {
            let u = table(&mut d, "users");
            u.name = "customers".into();
            u.columns[2].name = "full_name".into();
            u.columns.push(Column { name: "created_at".into(), type_name: "datetime".into(), nullable: false, default: Some("CURRENT_TIMESTAMP".into()), ..Default::default() });
        }
        {
            let o = table(&mut d, "orders");
            o.foreign_keys[0].ref_table = "customers".into();
            o.columns.retain(|c| c.name != "total");
            o.indexes.push(Index { name: "by_user".into(), columns: vec!["user_id".into()], unique: false, kind: None });
        }
        let p = plan(Dialect::Mysql, "shop", &m, &d);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(
            p.statements,
            vec![
                "RENAME TABLE `shop`.`users` TO `shop`.`customers`".to_string(),
                "ALTER TABLE `shop`.`orders`\n  DROP COLUMN `total`".to_string(),
                "ALTER TABLE `shop`.`customers`\n  CHANGE COLUMN `name` `full_name` varchar(100) NULL,\n  ADD COLUMN `created_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP AFTER `full_name`".to_string(),
                "CREATE INDEX `by_user` ON `shop`.`orders` (`user_id`)".to_string(),
            ]
        );
        // The renamed table's key is still the same key: not dropped and re-added.
        assert!(!p.statements.iter().any(|s| s.contains("FOREIGN KEY")));
        assert!(p.warnings.iter().any(|w| w.contains("orders.total")));
    }

    #[test]
    fn mysql_new_tables_get_keys_last_and_drops_come_first() {
        let m = mysql_model();
        let mut d = designed(&m);
        d.tables.retain(|t| t.name != "orders");
        let mut id = col("id", "bigint");
        id.original = None;
        id.nullable = false;
        id.auto_increment = true;
        let mut owner = col("user_id", "int(11)");
        owner.original = None;
        d.tables.push(Table {
            name: "tags".into(),
            columns: vec![id, owner],
            primary_key: vec!["id".into()],
            foreign_keys: vec![ForeignKey { name: "tags_user".into(), columns: vec!["user_id".into()], ref_table: "users".into(), ref_columns: vec!["id".into()], on_delete: "SET NULL".into(), on_update: String::new() }],
            ..Default::default()
        });
        let p = plan(Dialect::Mysql, "shop", &m, &d);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(p.statements[0], "DROP TABLE `shop`.`orders`");
        assert!(p.statements[1].starts_with("CREATE TABLE `shop`.`tags` (\n  `id` bigint NOT NULL AUTO_INCREMENT,"));
        assert!(p.statements[1].contains("PRIMARY KEY (`id`)"));
        assert_eq!(
            p.statements[2],
            "ALTER TABLE `shop`.`tags` ADD CONSTRAINT `tags_user` FOREIGN KEY (`user_id`) REFERENCES `shop`.`users` (`id`) ON DELETE SET NULL"
        );
    }

    #[test]
    fn mysql_changed_key_and_reorder() {
        let m = mysql_model();
        let mut d = designed(&m);
        {
            let o = table(&mut d, "orders");
            o.foreign_keys[0].on_delete = "RESTRICT".into();
            o.columns.swap(1, 2); // id, total, user_id
        }
        let p = plan(Dialect::Mysql, "shop", &m, &d);
        assert_eq!(p.statements[0], "ALTER TABLE `shop`.`orders` DROP FOREIGN KEY `orders_user`");
        assert!(p.statements[1].contains("CHANGE COLUMN `total` `total` decimal(10,2) NULL AFTER `id`"), "{}", p.statements[1]);
        assert!(p.statements.last().unwrap().contains("ADD CONSTRAINT `orders_user` FOREIGN KEY"));
    }

    #[test]
    fn validation_errors() {
        let m = mysql_model();
        let mut d = designed(&m);
        table(&mut d, "users").columns.push(col("email", "text"));
        table(&mut d, "orders").foreign_keys[0].ref_table = "nowhere".into();
        let p = plan(Dialect::Mysql, "shop", &m, &d);
        assert!(p.errors.iter().any(|e| e.contains("two columns named email")));
        assert!(p.errors.iter().any(|e| e.contains("missing table nowhere")));
    }

    #[test]
    fn locked_columns_are_refused() {
        let mut m = mysql_model();
        table(&mut m, "users").columns[2].locked = Some("It's a generated column.".into());
        let mut d = designed(&m);
        table(&mut d, "users").columns[2].type_name = "text".into();
        let p = plan(Dialect::Mysql, "shop", &m, &d);
        assert!(p.errors.iter().any(|e| e.contains("users.name")), "{:?}", p.errors);
    }

    #[test]
    fn mysql_default_formats() {
        assert_eq!(mysql_default(Some("abc".into()), "varchar", "", false).as_deref(), Some("'abc'"));
        assert_eq!(mysql_default(Some("0".into()), "int", "", false).as_deref(), Some("0"));
        assert_eq!(mysql_default(Some("CURRENT_TIMESTAMP".into()), "datetime", "DEFAULT_GENERATED", false).as_deref(), Some("CURRENT_TIMESTAMP"));
        assert_eq!(mysql_default(Some("NULL".into()), "varchar", "", true), None);
        assert_eq!(mysql_default(Some("'x'".into()), "varchar", "", true).as_deref(), Some("'x'"));
        assert_eq!(mysql_default(Some("CURRENT_TIMESTAMP".into()), "timestamp", "on update CURRENT_TIMESTAMP", false).as_deref(), Some("CURRENT_TIMESTAMP"));
    }

    // ---------- SQLite, end to end on an in-memory database ----------

    fn sqlite_db() -> rusqlite::Connection {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, email TEXT NOT NULL, name TEXT);
             CREATE INDEX users_email ON users (email);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER REFERENCES users (id) ON DELETE CASCADE, total REAL DEFAULT 0);
             CREATE TABLE audit (msg TEXT);
             CREATE TRIGGER users_audit AFTER INSERT ON users BEGIN INSERT INTO audit (msg) VALUES ('new ' || NEW.email); END;
             CREATE VIEW user_emails AS SELECT id, email FROM users;
             CREATE TABLE checked (n INTEGER CHECK (n > 0), m TEXT);
             INSERT INTO users (email, name) VALUES ('a@x', 'Ann'), ('b@x', 'Bob');
             INSERT INTO orders (user_id, total) VALUES (1, 10), (2, 20);",
        )
        .unwrap();
        c
    }

    #[test]
    fn sqlite_load() {
        let c = sqlite_db();
        let m = load_sqlite(&c, "main").unwrap();
        let users = m.tables.iter().find(|t| t.name == "users").unwrap();
        assert_eq!(users.primary_key, vec!["id"]);
        assert!(users.columns[0].auto_increment);
        assert!(!users.columns[1].nullable);
        assert_eq!(users.indexes[0].columns, vec!["email"]);
        assert_eq!(users.triggers.len(), 1);
        let orders = m.tables.iter().find(|t| t.name == "orders").unwrap();
        assert_eq!(orders.foreign_keys[0].ref_table, "users");
        assert_eq!(orders.foreign_keys[0].ref_columns, vec!["id"]);
        assert_eq!(orders.foreign_keys[0].on_delete, "CASCADE");
        assert_eq!(orders.columns[2].default.as_deref(), Some("0"));
        assert!(m.tables.iter().any(|t| t.name == "user_emails" && t.kind == TableKind::View));
        assert!(m.tables.iter().find(|t| t.name == "checked").unwrap().rebuild_blocker.as_deref().unwrap().contains("CHECK"));
    }

    #[test]
    fn sqlite_rebuild_keeps_data_view_trigger_and_keys() {
        let c = sqlite_db();
        let m = load_sqlite(&c, "main").unwrap();
        let mut d = designed(&m);
        {
            let u = table(&mut d, "users");
            // Make a column NOT NULL with a default (needs the rebuild) and add a column in the
            // middle. (A rename together with a rebuild is refused for tables with triggers.)
            u.columns[2].nullable = false;
            u.columns[2].default = Some("''".into());
            u.columns.insert(2, Column { name: "age".into(), type_name: "INTEGER".into(), nullable: true, ..Default::default() });
            u.indexes.push(Index { name: "users_name".into(), columns: vec!["name".into()], unique: false, kind: None });
        }
        {
            // orders has no triggers: rename a column and change its type in the same rebuild.
            let o = table(&mut d, "orders");
            o.columns[2].name = "amount".into();
            o.columns[2].type_name = "NUMERIC".into();
        }
        let p = plan(Dialect::Sqlite, "main", &m, &d);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(p.statements[0], "PRAGMA foreign_keys = OFF");
        assert!(p.statements.iter().any(|s| s == "ALTER TABLE \"orders\" RENAME COLUMN \"total\" TO \"amount\""));
        assert!(p.statements.iter().any(|s| s.starts_with("CREATE TABLE \"_tb_new_users\"")));
        assert!(p.statements.iter().any(|s| s.starts_with("CREATE TABLE \"_tb_new_orders\"")));

        let r = apply_sqlite(&c, &p.statements).unwrap();
        assert!(r.failed.is_none(), "{:?}", r.failed);

        let after = load_sqlite(&c, "main").unwrap();
        let users = after.tables.iter().find(|t| t.name == "users").unwrap();
        let names: Vec<&str> = users.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["id", "email", "age", "name"]);
        assert!(users.columns[0].auto_increment);
        assert_eq!(users.triggers.len(), 1, "trigger re-created");
        let mut ix: Vec<&str> = users.indexes.iter().map(|i| i.name.as_str()).collect();
        ix.sort();
        assert_eq!(ix, vec!["users_email", "users_name"]);
        let n: i64 = c.query_row("SELECT count(*) FROM user_emails", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "view still works");
        let bob: String = c.query_row("SELECT name FROM users WHERE id = 2", [], |r| r.get(0)).unwrap();
        assert_eq!(bob, "Bob");
        let orders = after.tables.iter().find(|t| t.name == "orders").unwrap();
        assert_eq!(orders.foreign_keys[0].ref_table, "users");
        assert_eq!(orders.foreign_keys[0].on_delete, "CASCADE");
        let total: f64 = c.query_row("SELECT sum(amount) FROM orders", [], |r| r.get(0)).unwrap();
        assert_eq!(total, 30.0);
        // The trigger still fires.
        c.execute("INSERT INTO users (email, name) VALUES ('c@x', 'Cy')", []).unwrap();
        let audits: i64 = c.query_row("SELECT count(*) FROM audit", [], |r| r.get(0)).unwrap();
        assert_eq!(audits, 3, "two from the setup, one now");
        // The loaded model now matches the design: nothing more to do.
        let again = plan(Dialect::Sqlite, "main", &after, &designed(&after));
        assert!(again.statements.is_empty(), "{:?}", again.statements);
    }

    #[test]
    fn sqlite_simple_changes_avoid_rebuild() {
        let c = sqlite_db();
        let m = load_sqlite(&c, "main").unwrap();
        let mut d = designed(&m);
        table(&mut d, "audit").name = "audit_log".into();
        table(&mut d, "orders").columns.push(Column { name: "note".into(), type_name: "TEXT".into(), nullable: true, ..Default::default() });
        let mut id = col("id", "INTEGER");
        id.original = None;
        id.primary_key = true;
        id.auto_increment = true;
        let mut uid = col("user_id", "INTEGER");
        uid.original = None;
        d.tables.push(Table {
            name: "tags".into(),
            columns: vec![id, uid],
            primary_key: vec!["id".into()],
            foreign_keys: vec![ForeignKey { name: "x".into(), columns: vec!["user_id".into()], ref_table: "users".into(), ref_columns: vec!["id".into()], on_delete: "CASCADE".into(), on_update: String::new() }],
            ..Default::default()
        });
        let p = plan(Dialect::Sqlite, "main", &m, &d);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert!(!p.statements.iter().any(|s| s.contains("_tb_new_")), "{:?}", p.statements);
        assert!(p.statements.contains(&"ALTER TABLE \"audit\" RENAME TO \"audit_log\"".to_string()));
        assert!(p.statements.contains(&"ALTER TABLE \"orders\" ADD COLUMN \"note\" TEXT".to_string()));
        assert!(p.statements.iter().any(|s| s.contains("\"id\" INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL")
            || s.contains("\"id\" INTEGER PRIMARY KEY AUTOINCREMENT")));
        let r = apply_sqlite(&c, &p.statements).unwrap();
        assert!(r.failed.is_none(), "{:?}", r.failed);
        let after = load_sqlite(&c, "main").unwrap();
        assert!(after.tables.iter().any(|t| t.name == "audit_log"));
        let tags = after.tables.iter().find(|t| t.name == "tags").unwrap();
        assert_eq!(tags.foreign_keys[0].on_delete, "CASCADE");
    }

    #[test]
    fn sqlite_refuses_rebuild_of_checked_table() {
        let c = sqlite_db();
        let m = load_sqlite(&c, "main").unwrap();
        let mut d = designed(&m);
        table(&mut d, "checked").columns.retain(|c| c.name != "m");
        let p = plan(Dialect::Sqlite, "main", &m, &d);
        assert!(p.errors.iter().any(|e| e.contains("checked") && e.contains("CHECK")), "{:?}", p.errors);
    }

    #[test]
    fn sqlite_rebuild_with_triggers_and_rename_is_refused() {
        let c = sqlite_db();
        let m = load_sqlite(&c, "main").unwrap();
        let mut d = designed(&m);
        {
            let u = table(&mut d, "users");
            u.name = "people".into();
            u.columns[2].nullable = false; // needs a rebuild
        }
        let p = plan(Dialect::Sqlite, "main", &m, &d);
        assert!(p.errors.iter().any(|e| e.contains("triggers")), "{:?}", p.errors);
    }

    #[test]
    fn sqlite_existing_orphans_dont_block_apply() {
        let c = sqlite_db();
        // An orphan row from before (written by a program that left foreign keys off).
        c.execute_batch("PRAGMA foreign_keys = OFF; INSERT INTO orders (user_id, total) VALUES (99, 1); PRAGMA foreign_keys = ON;").unwrap();
        let m = load_sqlite(&c, "main").unwrap();
        let mut d = designed(&m);
        table(&mut d, "orders").indexes.push(Index { name: "orders_total".into(), columns: vec!["total".into()], unique: false, kind: None });
        let p = plan(Dialect::Sqlite, "main", &m, &d);
        let r = apply_sqlite(&c, &p.statements).unwrap();
        assert!(r.failed.is_none(), "{:?}", r.failed);
    }

    fn request(database: &str, before: &SchemaModel, after: &SchemaModel, dialect: Dialect) -> ApplyRequest {
        let p = plan(dialect, database, before, after);
        ApplyRequest { database: database.into(), before: before.clone(), after: after.clone(), statements: p.statements }
    }

    #[test]
    fn sqlite_apply_refuses_a_plan_made_on_an_old_structure() {
        let c = sqlite_db();
        let m = load_sqlite(&c, "main").unwrap();
        let mut d = designed(&m);
        table(&mut d, "orders").columns.retain(|c| c.name != "total"); // a rebuild
        let req = request("main", &m, &d, Dialect::Sqlite);
        // Meanwhile, in a SQL tab: a new column, with data the plan doesn't know about.
        c.execute_batch("ALTER TABLE orders ADD COLUMN phone TEXT; UPDATE orders SET phone = 'kept';").unwrap();
        let err = apply_sqlite_checked(&c, &req).unwrap_err();
        assert!(err.contains("changed since the designer read it"), "{err}");
        let n: i64 = c.query_row("SELECT count(*) FROM orders WHERE phone = 'kept'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "nothing ran");
        // Planned again on the structure as it is now, it runs and keeps the new column.
        let now = load_sqlite(&c, "main").unwrap();
        let mut d = designed(&now);
        table(&mut d, "orders").columns.retain(|c| c.name != "total");
        let r = apply_sqlite_checked(&c, &request("main", &now, &d, Dialect::Sqlite)).unwrap();
        assert!(r.failed.is_none(), "{:?}", r.failed);
        let n: i64 = c.query_row("SELECT count(*) FROM orders WHERE phone = 'kept'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn apply_refuses_statements_that_dont_match_the_design() {
        let c = sqlite_db();
        let m = load_sqlite(&c, "main").unwrap();
        let mut req = request("main", &m, &designed(&m), Dialect::Sqlite);
        req.statements = vec!["DROP TABLE orders".into()];
        assert!(apply_sqlite_checked(&c, &req).unwrap_err().contains("no longer matches"));
        assert!(load_sqlite(&c, "main").unwrap().tables.iter().any(|t| t.name == "orders"));
    }

    #[test]
    fn sqlite_expression_defaults_survive_a_rebuild() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE events (id INTEGER PRIMARY KEY, created_at TEXT DEFAULT (datetime('now')), n INTEGER DEFAULT -1, s TEXT DEFAULT 'it''s', title TEXT);
             INSERT INTO events (title) VALUES ('a');",
        )
        .unwrap();
        let m = load_sqlite(&c, "main").unwrap();
        let mut d = designed(&m);
        {
            let t = table(&mut d, "events");
            t.columns[4].nullable = false;
            t.columns[4].default = Some("''".into());
        }
        let p = plan(Dialect::Sqlite, "main", &m, &d);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert!(p.statements.iter().any(|s| s.contains("DEFAULT (datetime('now'))")), "{:?}", p.statements);
        assert!(p.statements.iter().any(|s| s.contains("DEFAULT -1") && s.contains("DEFAULT 'it''s'")), "{:?}", p.statements);
        let r = apply_sqlite(&c, &p.statements).unwrap();
        assert!(r.failed.is_none(), "{:?}", r.failed);
        c.execute("INSERT INTO events (title) VALUES ('b')", []).unwrap();
        let stamped: i64 = c.query_row("SELECT count(*) FROM events WHERE created_at IS NOT NULL", [], |r| r.get(0)).unwrap();
        assert_eq!(stamped, 2);
        let after = load_sqlite(&c, "main").unwrap();
        assert!(plan(Dialect::Sqlite, "main", &after, &designed(&after)).statements.is_empty());
        assert!(sqlite_default_literal("CURRENT_TIMESTAMP"));
        assert!(sqlite_default_literal("X'00ff'"));
        assert!(sqlite_default_literal("1.5e3"));
        assert!(!sqlite_default_literal("'a' || 'b'"));
        assert!(!sqlite_default_literal("(1)+(2)"));
    }

    #[test]
    fn sqlite_odd_but_valid_tables_dont_block_other_changes() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE kv (key, value);
             CREATE VIRTUAL TABLE docs USING fts5 (body);
             CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE TABLE child (pid INTEGER REFERENCES Parent (ID));
             CREATE TABLE other (a TEXT);",
        )
        .unwrap();
        let m = load_sqlite(&c, "main").unwrap();
        let docs = m.tables.iter().find(|t| t.name == "docs").unwrap();
        assert!(docs.locked.is_some(), "virtual table is locked");
        assert!(m.tables.iter().find(|t| t.name == "docs_config").unwrap().locked.is_some(), "shadow table is locked");
        let child = m.tables.iter().find(|t| t.name == "child").unwrap();
        assert_eq!(child.foreign_keys[0].ref_table, "parent");
        assert_eq!(child.foreign_keys[0].ref_columns, vec!["id"]);

        let mut d = designed(&m);
        table(&mut d, "other").columns.push(Column { name: "b".into(), type_name: "TEXT".into(), nullable: true, ..Default::default() });
        // A changed table with a typeless column and a key spelled in another case is fine too.
        table(&mut d, "child").columns.push(Column { name: "note".into(), type_name: String::new(), nullable: true, ..Default::default() });
        let p = plan(Dialect::Sqlite, "main", &m, &d);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert!(apply_sqlite(&c, &p.statements).unwrap().failed.is_none());

        // The virtual table itself can't be changed or dropped.
        let mut d = designed(&m);
        table(&mut d, "docs").columns[0].type_name = "TEXT".into();
        d.tables.retain(|t| t.name != "docs_data");
        let p = plan(Dialect::Sqlite, "main", &m, &d);
        assert!(p.errors.iter().any(|e| e.contains("docs can't be changed")), "{:?}", p.errors);
        assert!(p.errors.iter().any(|e| e.contains("docs_data can't be dropped")), "{:?}", p.errors);
    }

    #[test]
    fn loaded_model_survives_the_trip_through_the_ui() {
        // Apply compares the `before` the UI sends back with a fresh load: they must be equal
        // after JSON both ways, or every Apply would be refused.
        let c = sqlite_db();
        c.execute_batch("CREATE VIRTUAL TABLE docs USING fts5 (body); CREATE TABLE ev (t TEXT DEFAULT (datetime('now')), k);").unwrap();
        let m = load_sqlite(&c, "main").unwrap();
        let back: SchemaModel = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(back, m);
        assert_eq!(load_sqlite(&c, "main").unwrap(), m, "loading is repeatable");
        let mut my = mysql_model();
        table(&mut my, "users").columns[1].extra = Some("COLLATE utf8mb4_bin".into());
        let back: SchemaModel = serde_json::from_str(&serde_json::to_string(&my).unwrap()).unwrap();
        assert_eq!(back, my);
    }

    #[test]
    fn untouched_tables_with_case_twins_dont_block_mysql() {
        let mut m = mysql_model();
        let mut twin = m.tables[1].clone();
        twin.name = "Users".into();
        m.tables.push(twin);
        let mut d = designed(&m);
        table(&mut d, "orders").columns.push(col("note", "text"));
        let p = plan(Dialect::Mysql, "shop", &m, &d);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
    }

    #[test]
    fn mysql_type_and_not_null_changes_warn() {
        let m = mysql_model();
        let mut d = designed(&m);
        {
            let u = table(&mut d, "users");
            u.columns[2].type_name = "varchar(20)".into();
            u.columns[1].nullable = false;
        }
        let p = plan(Dialect::Mysql, "shop", &m, &d);
        assert!(p.warnings.iter().any(|w| w.contains("users.name from varchar(100) to varchar(20)")), "{:?}", p.warnings);
        assert!(p.warnings.iter().any(|w| w.contains("users.email NOT NULL")), "{:?}", p.warnings);
    }

    #[test]
    fn sqlite_rebuild_refused_when_it_would_lose_clauses() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT, age INTEGER);
             CREATE UNIQUE INDEX users_email ON users (email COLLATE NOCASE);
             CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE TABLE child (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES parent (id) DEFERRABLE INITIALLY DEFERRED, x TEXT);
             CREATE TABLE plain (id INTEGER PRIMARY KEY, x TEXT NOT NULL ON CONFLICT REPLACE DEFAULT '', y TEXT);",
        )
        .unwrap();
        let m = load_sqlite(&c, "main").unwrap();
        for name in ["users", "child", "plain"] {
            let mut d = designed(&m);
            let t = table(&mut d, name);
            let last = t.columns.len() - 1;
            t.columns[last].type_name = "BLOB".into(); // needs a rebuild
            let p = plan(Dialect::Sqlite, "main", &m, &d);
            assert!(p.errors.iter().any(|e| e.contains(&format!("Table {name} can't be changed this way"))), "{name}: {:?}", p.errors);
        }
        let blocker = |n: &str| m.tables.iter().find(|t| t.name == n).unwrap().rebuild_blocker.clone().unwrap_or_default();
        assert!(blocker("users").contains("DESC or COLLATE"));
        assert!(blocker("child").contains("deferrable"));
        assert!(blocker("plain").contains("ON CONFLICT"));
    }

    #[test]
    fn sqlite_rebuild_keeps_rowids_without_an_integer_key() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE notes (title TEXT, body TEXT);
             INSERT INTO notes VALUES ('a', '1'), ('b', '2'), ('c', '3');
             DELETE FROM notes WHERE title = 'b';",
        )
        .unwrap();
        let m = load_sqlite(&c, "main").unwrap();
        let mut d = designed(&m);
        table(&mut d, "notes").columns[1].nullable = false;
        let p = plan(Dialect::Sqlite, "main", &m, &d);
        assert!(p.statements.iter().any(|s| s.contains("(rowid, \"title\", \"body\") SELECT rowid,")), "{:?}", p.statements);
        assert!(apply_sqlite(&c, &p.statements).unwrap().failed.is_none());
        let id: i64 = c.query_row("SELECT rowid FROM notes WHERE title = 'c'", [], |r| r.get(0)).unwrap();
        assert_eq!(id, 3, "rowid kept, not renumbered");
    }

    #[test]
    fn sqlite_failure_rolls_back_and_restores_pragmas() {
        let c = sqlite_db();
        c.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        let m = load_sqlite(&c, "main").unwrap();
        let mut d = designed(&m);
        // Point orders.user_id at a table with no matching rows: the foreign key check fails.
        let mut id = col("id", "INTEGER");
        id.original = None;
        id.primary_key = true;
        d.tables.push(Table { name: "people".into(), columns: vec![id], primary_key: vec!["id".into()], ..Default::default() });
        table(&mut d, "orders").foreign_keys[0].ref_table = "people".into();
        let p = plan(Dialect::Sqlite, "main", &m, &d);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let r = apply_sqlite(&c, &p.statements).unwrap();
        let f = r.failed.expect("foreign key check fails");
        assert!(is_fk_check(&f.statement));
        assert!(r.rolled_back);
        assert!(c.is_autocommit());
        let fk: i64 = c.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).unwrap();
        assert_eq!(fk, 1);
        let still = load_sqlite(&c, "main").unwrap();
        assert!(!still.tables.iter().any(|t| t.name == "people"));
        assert_eq!(still.tables.iter().find(|t| t.name == "orders").unwrap().foreign_keys[0].ref_table, "users");
    }
}
