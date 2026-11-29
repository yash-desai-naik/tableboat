# Syncing tables between connections

Sync copies tables from one connection (the **source**) to another (the **destination**), one way.
The usual case is refreshing a local copy of a dev, beta or production database. The reverse, from a
local copy back to a server, is possible too, but only with Danger mode turned on.

## What a sync does: mirror by primary key

After a sync, each selected destination table **equals** the source table. Rows are matched by
their primary key:

- rows that are in the source but not in the destination are **inserted**;
- rows that are in both but differ in any column are **updated** (all the synced columns are written, so
  a column with `ON UPDATE CURRENT_TIMESTAMP` keeps the source's value);
- rows that are only in the destination are **deleted**.

**Deletes are part of a sync.** If the source table is empty, the destination table ends up empty
too. Every run starts with a dry run that shows these counts, and you look at them before anything
is written.

Values are copied exactly as the source stores them: NULLs stay NULL, binary data stays binary, and
in SQLite a value keeps its storage class (the integer `1` and the text `'1'` count as different).

## Opening the Sync dialog

- **One table:** right-click it in the sidebar and choose **Sync Table…**.
- **A whole database:** right-click the database and choose **Sync Database…**; every table is
  ticked.
- **Command palette** (Ctrl+Shift+P, ⌘⇧P on macOS): **Sync Tables Between Connections…**.

The source starts as the window's connection and database. The dialog opens its own connections to
both sides and closes them when it closes. The window's connection isn't touched, and the
destination isn't remembered as the window's connection. A connection that asks for its password
every time asks for it here too.

## Step by step

1. **Source** and **Destination:** pick a saved connection and a database for each. The strip at the
   top always shows the direction, **Source → Destination**, with the destination in its connection
   colour and marked **LOCAL** or **REMOTE**.
2. **Tables:** tick the tables to sync. **Create missing tables in the destination** (off by
   default) creates a table that the destination doesn't have, from the source's definition.
3. **Plan.** A dry run that writes nothing. For each table you see what would be inserted, updated,
   deleted and left unchanged. Click a table name to see up to five example rows of each kind:
   inserted rows, deleted rows, and for updates each changed column as old → new. Tables that can't
   be synced are listed with the reason.
4. **Apply** is enabled once there's a plan with changes and the safety conditions below are met.
   While it runs you see the table and the number of rows read. **Cancel** rolls everything back.
5. **Result:** the final counts per table and the backup file, if one was made.

Changing anything (a connection, a database, the tables, the create option) throws the plan away;
plan again.

## How Apply works

- Apply never trusts the plan's numbers. It reads both sides again inside **one transaction** on
  the destination and applies the differences as it finds them. The counts in the result are the
  real ones.
- If a table would now lose **more rows than the plan showed**, the data changed since the plan:
  the whole run is rolled back and you're asked to plan again.
- Values are sent as bound parameters, in batches. In each batch deletes run first, then updates,
  then inserts.
- Foreign keys are off on the destination while it runs (`SET FOREIGN_KEY_CHECKS = 0` for MySQL
  and MariaDB, `PRAGMA foreign_keys = OFF` for SQLite, on the sync's own connection only). Tables
  can be synced in any order, and `ON DELETE CASCADE` and `ON DELETE SET NULL` don't fire, so
  tables you didn't select aren't changed. Foreign keys aren't checked afterwards either: if you
  sync a parent table without its child tables, child rows can be left pointing at deleted rows.
  Sync the related tables together when that matters.
- **Any error rolls everything back**, and the message names the table and the row that failed
  (for example `Inserting the row id = 2 in orders failed: …`). On MySQL and MariaDB the sync's
  connection runs with `autocommit = 0`, so even when the server rolls the transaction back by
  itself (a deadlock), nothing that runs afterwards can be committed.
- On MySQL and MariaDB both sides use UTC (`time_zone = '+00:00'`) for the run, so `TIMESTAMP`
  values don't shift between servers in different time zones. The destination also gets
  `NO_AUTO_VALUE_ON_ZERO`, so a row with id 0 keeps id 0, and zero dates (`0000-00-00`) are allowed
  for the run. Strict mode is left as the server has it.
- Tables whose plan showed no changes are skipped (not backed up, not touched).

## Local or remote

A destination is **local** when:

- it's a SQLite file, or it's a server at `localhost`, `127.0.0.1` or `::1`, reached **without** an
  SSH tunnel, **and tagged Local** in its connection settings;
- **and** its tag isn't production-like: a tag containing "prod" (Production, prod, PROD-EU…) or
  "live" (Live, Live-EU…) makes it remote wherever it is.

Everything else is **remote**: another computer, a server through an SSH tunnel, anything tagged
as production, and a server on localhost that isn't tagged Local. Production databases are often
reached through a port on localhost (an `ssh -L` tunnel, cloud-sql-proxy, `kubectl port-forward`,
a Docker port), and Tableboat can't tell those from a copy on your computer. To sync into your own
local MySQL or MariaDB copy without Danger mode, edit its connection and set the tag to **Local**,
then pick it again as the destination in the Sync dialog.

## Danger mode (remote destinations)

Writing to a remote destination is refused unless you turn on **Danger mode** in the dialog. It
shows a red warning with the destination's name, host and database and the exact numbers of rows
that would be deleted, inserted and updated. Apply stays disabled until you **type the
destination connection's name** exactly as it appears in the connection list. Tableboat checks this
again in the app's core, not just on screen.

## Automatic backups

Before applying to a **remote** destination, Tableboat always backs up the destination tables that
the sync changes: their structure and all their rows, as a SQL script. For local destinations the
backup is optional and off by default (**Back up the destination tables first**).

- Backups are saved in the app's data folder under `sync-backups`, named
  `<date>-<time>-<connection>-<database>.sql` (the time is UTC), for example
  `sync-backups/20261129-153012-Shop_prod-shop.sql`. The data folder is `%APPDATA%\Tableboat` on
  Windows and `~/Library/Application Support/Tableboat` on macOS.
- The result shows the backup's path, with **Copy path** and **Show folder**.
- **If the backup fails, nothing is applied.**
- Tableboat doesn't delete old backups; clear the folder yourself when you no longer need them.

### Restoring from a backup

The backup drops and recreates each table it contains, then inserts the rows it had before the sync:

- **From a terminal (simplest):** `tb query "<connection>" -d <database> -i "<backup file>.sql"`.
- **In Tableboat:** open the destination connection, paste the file's contents into a SQL editor tab
  and run all of it (fine for small backups).
- Or with the server's own client: `mysql <database> < backup.sql`, `sqlite3 file.db < backup.sql`.

## History

Every applied sync is added to `sync-history.jsonl` in the app's data folder: one JSON line with the
time, the source and destination (name, host or file, database), each table's counts and the backup
file.

## Limits

- **Same kind of database only:** MySQL ↔ MariaDB, or SQLite ↔ SQLite. Anything else is refused.
- **MongoDB isn't supported** in this version.
- **A primary key is required.** Tables without one are refused, because their rows can't be
  matched. The destination's primary key must be the same columns as the source's.
- **Table names:** the destination table with the same name is used; if there's none, the one
  whose name differs only in case. If the destination has several tables whose names differ only
  in case (`Orders` and `orders` on a case-sensitive server) and none matches exactly, the table
  is refused.
- **Columns:** the destination needs every source column (matched by name). Columns that differ in
  type are synced anyway, with a warning. Extra columns in the destination are left alone if they
  allow NULL or have a default; otherwise the table is refused. Computed (generated) columns are
  never written. Columns whose default is an expression (`DEFAULT CURRENT_TIMESTAMP`,
  `DEFAULT (uuid())`) aren't computed: they're copied like any other.
- **Create missing tables** uses the source's `CREATE TABLE`. In MySQL that includes the table's
  indexes and foreign keys; in SQLite it's the table only, without its separate indexes and
  triggers (add those yourself, or use Export to copy the structure).
- **SQLite:** only the `main` database of a file. A SQLite file on a network or WSL path is opened
  read-only and can't be a destination.
- **Triggers fire** on the destination for every insert, update and delete the sync makes.
- **MySQL DDL:** MySQL can't roll back `CREATE TABLE`, so missing tables are created **before** the
  transaction starts. If the sync then fails, they stay (empty). Tables that don't support
  transactions (MyISAM, MEMORY) can't be rolled back either. Use InnoDB.
- **Ordering:** both sides are read in primary-key order. Keys that the server doesn't sort byte by
  byte (text keys with a case-insensitive collation, decimals, ENUM) are read in byte order instead.
  That's slower on big tables because the key index can't be used. The plan shows when it happened.
- Memory stays small: both sides are read a page at a time, at most 2,000 rows and about 8 MB of
  values per page (fewer rows when they're wide, down to one row at a time), and only a few example
  rows are kept. The first page of a table has 16 rows and later pages grow from the biggest row
  seen so far, so a table whose rows suddenly get much bigger part-way through can take more memory
  for one page; one very big value (a 500 MB blob) is held in memory whole.
- A sync of a big table reads the whole table on both sides, so it takes about as long as reading
  it twice.

## Recovering a table from your local copy

Say someone ran `DELETE FROM customers` on production, and you have a local copy of that database
from yesterday.

1. Open your **local copy** (for example "Shop local", a MySQL server on localhost tagged Local, or a
   SQLite file).
2. Right-click `customers` in the sidebar and choose **Sync Table…**. The source is your local copy,
   with `customers` ticked.
3. **Destination:** choose the production connection ("Shop prod") and its database. The strip shows
   **Shop local / shop → Shop prod / shop** and **REMOTE**.
4. **Plan.** You should see thousands of rows to **insert** and 0 to delete. If the plan shows
   deletes, look at the example rows first: anything added to production since your copy was made
   will be deleted, because the table is mirrored.
5. Turn on **Danger mode**, read the warning, and type `Shop prod`.
6. **Apply to Shop prod.** Tableboat backs up production's `customers` first (now empty, but the
   backup is still made), then inserts the rows in one transaction.
7. Check the result. If something looks wrong, restore the backup file from the result (see
   Restoring from a backup).
