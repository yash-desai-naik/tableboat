# Exporting tables and databases

Tableboat exports a table, a view, several tables or a whole database to files. Exports run inside
the app: the rows are read a page at a time (5,000 rows) and written straight to disk, so a table of
any size never sits in memory (Excel workbooks are the one exception; see below).

## Opening the Export dialog

- **A whole database:** right-click the database in the sidebar and choose **Export Database…**, or
  run **Export Database…** from the command palette (Ctrl+Shift+P, ⌘⇧P on macOS). Every table is
  ticked; views are not.
- **One table or view:** right-click it in the sidebar and choose **Export Table…** or **Export
  View…**. Only that one is ticked.

In the dialog:

1. **Tables** (or **Collections**): tick what to export. The filter box narrows the list; **All** and
   **None** tick or untick the ones the filter shows. Views are marked "view"; exporting a view writes
   its rows (in a SQL script, its `CREATE VIEW`).
2. **Format** and its options (below).
3. **Destination:** a file when everything goes into one file (a SQL script, an Excel workbook, a
   mongosh script, or any format with just one table ticked), otherwise a folder that gets one file
   per table, named after the table (`orders.csv`). Names that differ only in case get " (2)", and
   characters Windows doesn't allow in file names become `_`.
4. **Export.** If the folder already holds files with the same names, Tableboat lists them and asks
   before replacing them.

While it runs you see the table being written, how many rows so far, and a bar for the tables done.
**Cancel** stops it, including a query that is still running on the server. A cancelled or failed
export leaves no files behind and doesn't touch files that were already there: everything is written
to `name.tbpart` files first and renamed when the whole export has finished.

When it's done, the dialog shows the rows and files written, and anything worth knowing (rows that
didn't fit in Excel, for example). **Show in Folder** opens Explorer or Finder with the file selected
(or opens the folder).

## Formats for MySQL, MariaDB and SQLite

| Format | Files | Notes |
|---|---|---|
| SQL script | one `.sql` | Structure and data, structure only, or data only. Optional `DROP … IF EXISTS` before each `CREATE`. Rows per `INSERT` (default 200). MySQL: optionally the database's functions, procedures and triggers (ticked for a whole-database export; only the triggers of the tables in the script). SQLite: the tables' indexes and triggers come with the structure. |
| CSV | one per table | Header row on or off; comma, semicolon, tab or pipe. A tab makes `.tsv` files. Starts with a UTF-8 byte order mark, so Excel shows non-English text correctly. NULL is an empty cell. |
| JSON | one per table | An array of objects, one per row. Numbers are written exactly as stored (no rounding of big integers or decimals), NULL as `null`, JSON columns as nested JSON. |
| JSON Lines | one per table (`.jsonl`) | One object per line, same values as JSON. |
| Markdown | one per table | A Markdown table; line breaks inside values become `<br>`. |
| Excel workbook | one `.xlsx` | A sheet per table with a bold, frozen header row. Numbers up to 15 digits are Excel numbers; longer ones stay text so they aren't rounded. |
| SQL INSERT statements | one per table | Only the rows, as `INSERT` statements (rows per statement configurable), for loading into a table that already exists. |

A SQL script from MySQL turns off foreign-key and unique checks while loading and back on at the
end; from SQLite it runs in one transaction with foreign keys off. Load it with the SQL editor
(Run All Statements), the `mysql` or `sqlite3` client, or `tb query <connection> -i script.sql`. MySQL
generated columns are left out of the `INSERT`s, since the server computes them.

Binary values are written as hex (`0x…` in CSV and JSON; `0x…` for MySQL and `X'…'` for SQLite in
SQL).

### Excel limits

- A sheet holds at most 1,048,575 rows below its header. A bigger table stops there, and the summary
  says so.
- A cell holds at most 32,767 characters; longer text is cut, and the summary says so.
- The workbook is built in memory and saved at the end, so an export of millions of rows can use a
  lot of memory. Use CSV for very large tables.

## Formats for MongoDB

| Format | Files | Notes |
|---|---|---|
| Extended JSON array | one per collection | Relaxed Extended JSON by default (`{"$oid": …}`, `{"$date": …}`); tick **Canonical Extended JSON** to spell out every type (`{"$numberLong": "5"}`) so it restores exactly. `mongoimport --jsonArray` reads it. |
| JSON Lines | one per collection (`.jsonl`) | One document per line, relaxed or canonical. Plain `mongoimport` reads it (the same layout as `mongoexport`). |
| CSV | one per collection | Nested fields become dotted columns (`address.city`). The columns are every field found in the first 1,000 documents, `_id` first; fields that only appear later are left out (the summary says when that happened). Arrays are written as JSON text, ObjectIds as their hex, dates as ISO 8601. |
| mongosh script | one `.js` | `db.getCollection("…").insertMany([…])` statements in batches (default 500 documents), in mongosh syntax (`ObjectId(…)`, `ISODate(…)`, `NumberLong(…)`), so types are kept. Paste it into mongosh while using the target database, or run `mongosh <url> file.js`. |

Documents are read with a cursor in the server's natural order; Cancel stops at once, even while
waiting for the server.

## For developers

- UI: `src/features/export/` (`ExportDialog.tsx`, `exportApi.ts`, `export.css`), opened through
  `openFeature({ kind: "export", database, tables? })` in `src/features/host.tsx`.
- Commands (`src-tauri/src/cmd_export.rs`): `export_targets` (the files an export would write, and
  which exist), `export_run` (runs it; progress arrives as `export:progress` events with the
  dialog's `jobId`, at most four a second plus one per finished table), `export_cancel` and
  `export_reveal` (only for paths an export wrote in this run of the app).
- The work is `db::export::export` in the window-free core, with `ExportOptions`, a `Cancel` and a
  progress callback. The SQL script is `db::export::script_sql`, which `db::export::dump` (the `tb`
  command line, Claude's tools and backups) also uses with its fixed options. Per-table files are
  streamed by `results::RowWriter`; Excel sheets by `results::xlsx_header` / `xlsx_rows`.
- Tests: `cargo test --lib export::tests` builds a throwaway SQLite file, exports it in every SQL
  format, loads the SQL script into a new file and compares the rows, and checks cancel and file
  naming. The MySQL and MongoDB paths need a server and are not covered by these tests.
