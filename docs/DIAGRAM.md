# Diagram and schema designer

Tableboat draws a database's tables and the foreign keys between them (**Show Diagram**), and lets you
design tables on the same canvas and turn the design into SQL (**Design Schema…**). Open either from a
database's right-click menu in the sidebar, or from the command palette (Ctrl+Shift+P, category
"Database"). Each opens as a tab; the tabs aren't reopened after a restart.

## What the diagram shows

- One card per table: its name, then every column with its type (muted). **PK** marks primary-key
  columns, **FK** columns that are part of a foreign key. Columns that can't be NULL are in bold.
  Hover a column for its full definition (default, auto increment, comment).
- Views are shown too, with a violet top edge instead of a blue one. They have no relations.
- A line for every foreign key, drawn between the exact columns: a crow's foot at the table that holds
  the key (the "many" side) and a bar at the table it points to (the "one" side). Hover a line to see
  the key. A key on more than one column is drawn from its first column.
- MySQL / MariaDB: read from `information_schema` in four queries. Keys that point into another
  database aren't drawn. SQLite: from `sqlite_master` and the table, index and foreign-key pragmas.
- MongoDB: one card per collection, with the fields found in up to 20 documents of each and the type
  seen most often. MongoDB has no foreign keys, so there are no lines, and the designer isn't
  available.

The first time, tables are arranged automatically: tables linked by keys are kept together, with the
tables being pointed at on the left of the tables pointing at them, and unrelated tables in a grid.
Card positions are saved per connection and database whenever you move a card (in
`state/diagram-<connection id>.json` in the data folder), so the next diagram opens as you left it.
**Arrange** (the toolbar button left of Export) lays everything out again.

## Choosing the tables to draw

A big database is easier to understand a few tables at a time. The **tables** button in the toolbar
(it reads e.g. "12 of 312 tables", or "All 30 tables") opens a list on the left:

- Tick or untick tables one by one. A newly ticked table is placed next to a table it's linked to and
  brought into view.
- **All** / **None**; with text in the filter box: **Add N matching** and **Only matching** (e.g. type
  `order` to draw every order table).
- **+ Related** adds every table linked by a foreign key to the ones drawn now (either direction).
  Press it again to go one step further out.
- **Only around** *table* (when a table is selected): just that table and the tables it's linked to.
- The number after each name is how many tables it's linked to.

Bulk changes arrange the chosen tables again and fit them on screen. **Find table** searches every
table, also the ones not drawn: Enter adds the match to the diagram and jumps to it.

A database with more than 40 tables opens with nothing drawn and the list open. Smaller ones draw
everything. The choice is remembered per connection and database (in
`state/diagram-tables-<connection id>.json`), for the diagram and the designer alike.

In the sidebar, right-click a table and choose **Show in Diagram** to draw just that table and the
tables it's linked to.

In the designer, tables you add are always drawn. Tables that aren't drawn are still part of the
design: the generated SQL never drops or changes a table just because it's hidden.

## Moving around

| | |
|---|---|
| Drag empty space, or hold Space and drag anywhere, or drag with the middle button | pan |
| Mouse wheel / Shift+wheel | scroll up-down / left-right |
| Ctrl+wheel (⌘+wheel on macOS), or the − / + buttons | zoom at the pointer |
| **Fit** | the whole diagram on screen; click the percentage to go back to 100 % |
| Drag a card | move it |
| Click a card | highlight it, the tables it's linked to and the lines between them |
| Click a line | select the table that holds the key |
| Double-click a card | open the table or view in a tab (in the designer: tables that already exist) |
| Find table (toolbar) | highlights matching tables; Enter jumps to the next one, Shift+Enter back |

Zoomed out below about 40 %, cards show just their names and lines meet the headers. Only the cards
and lines near the screen are drawn, so large databases (hundreds of tables) stay smooth, and nothing
runs while you aren't touching the diagram.

**Export** (download button) saves the tables that are drawn (not just what's on screen), as SVG or PNG in the
current theme's colours. Very large diagrams are scaled down in the PNG to keep memory use reasonable;
the SVG is always full size.

## Designing a schema

**Design Schema…** opens the designer on the database's current tables (MySQL, MariaDB and SQLite).
Nothing is changed in the database until you choose **Apply…**.

- **Add a table** with the + button; it appears in the middle of the screen with an `id` primary key.
- **Select a table** to edit it in the panel on the right: rename it, delete it (also the Delete key),
  and edit its columns: name, type (pick a suggestion or type any type), NOT NULL, primary key, auto
  increment and default. Defaults are SQL expressions: `'text'`, `0`, `CURRENT_TIMESTAMP`. MySQL
  columns also have a comment. ↑ ↓ reorder columns, × removes one.
- **Add a foreign key** by dragging the dot at the right end of a column (it appears on hover) onto a
  column of another table (or the same table), then choose its name and ON DELETE / ON UPDATE. Change
  those or remove the key in the side panel.
- **Indexes**: add, rename, set the columns (separated by commas) and Unique in the side panel.
- Renaming a table or column also updates the keys and indexes that use it; deleting a table removes
  the keys that point at it. A name that another table (or another column of the same table) already
  has isn't applied: the field turns red and the design keeps the last free name until you type one
  that is free, so passing through a taken name while typing never re-points the other one's keys.
- New tables have a green border, changed ones an amber border; new columns are tinted green.
- **Undo / redo**: Ctrl+Z and Ctrl+Y (or Ctrl+Shift+Z), or the toolbar arrows. While you type in a
  field, the field's own undo applies; a run of typing in one field is one undo step.
- Design edits are kept while you switch tabs, and when you press Refresh or Reload. If the database's
  structure changed meanwhile (say, you ran some DDL in a SQL tab), you're asked whether to start the
  design again from the database. If you choose No, your edits stay to look at or copy, but Apply is
  refused until the design starts again from the database. Edits are lost when the tab is closed
  (there is no warning yet).

### Changes and Apply

The **Changes** panel under the canvas shows the exact SQL that would turn the database into the
design, updated as you edit, with warnings (e.g. "Dropping column x deletes its data") and problems
that must be fixed first (duplicate names, a key pointing at a missing column, an impossible change).

- **Open in SQL Editor** puts the SQL in a new SQL tab, to read, change or run yourself.
- **Apply…** shows the SQL again and runs it statement by statement, stopping at the first error. It
  says which statement failed and why. Then the diagram and the sidebar are reloaded.
- Right before running, Apply reads the structure again and compares it with the one the SQL was
  made from. If anything changed since (DDL run in a SQL tab, another designer tab, another program),
  nothing is run and you're asked to reload the designer and check the changes again. The SQL is also
  planned once more from the design and must match what you confirmed. (On SQLite this check and the
  run happen while Tableboat holds the connection, so nothing else in Tableboat can slip in between;
  another program, or on MySQL another client, could still change the table in the moment between
  the check and the run.)
- Only tables you added or changed are checked for problems. Tables left as they were loaded aren't,
  even when they look odd to the designer (a SQLite column without a type, MySQL tables whose names
  differ only in case).
- A connection tagged **Production** gets a red reminder in the Apply dialog.

### MySQL and MariaDB

- Every name is written with its database (`` `shop`.`users` ``), so the SQL runs correctly from any
  SQL tab.
- The order is: drop changed or removed foreign keys and indexes, drop tables, rename tables, one
  `ALTER TABLE` per changed table (`DROP COLUMN`, `CHANGE COLUMN` for renames, type changes and moves,
  `ADD COLUMN … AFTER`, primary key), create new tables, create indexes, then add foreign keys (last,
  so they can point at tables created in the same run).
- **MySQL can't roll back DDL.** Each statement is committed as it runs. If one fails, the statements
  before it stay applied and the rest don't run; the designer then reloads and shows the database as
  it really is (your remaining edits are dropped, so nothing is applied twice).
- A changed column is re-stated in full. Its `ON UPDATE …` clause and a collation that differs from
  the table's are kept. Generated columns can't be changed in the designer.
- Apply runs in strict mode (`STRICT_ALL_TABLES` added to the session's `sql_mode`, put back
  afterwards), so a type change that would cut values, or NOT NULL on a column that holds NULLs,
  fails with an error instead of quietly changing the data. The Changes panel warns about every
  type change and every column made NOT NULL. If you run the SQL yourself from a SQL tab, it runs in
  that session's `sql_mode`, which may not be strict.
- Renaming a table with `RENAME TABLE` keeps the foreign keys that point at it.

### SQLite

- The whole change runs in **one transaction** with foreign keys switched off, and
  `PRAGMA foreign_key_check` runs before the commit: if any statement fails, or the change leaves
  more rows breaking a foreign key than there were before, everything is rolled back. (Rows that
  already broke a key before don't block the change.) The connection's `foreign_keys` and
  `legacy_alter_table` settings are put back afterwards.
- Done in place: renaming tables and columns (`ALTER TABLE … RENAME`, which also updates keys, views
  and triggers that use them), adding a column at the end that is nullable or has a default, creating
  and dropping indexes and tables.
- Everything else (changing a column's type, NOT NULL, default, primary key or position, dropping a
  column, adding or changing foreign keys) uses SQLite's documented table rebuild: create the new
  table, copy the rows, drop the old table, rename the new one, re-create its indexes and triggers.
- A rebuild of a table with triggers, together with a rename of that table or its columns in the
  same Apply, is refused: apply the rename first, then the other change (the triggers are re-created
  from their text as loaded).
- A rebuild is **refused** (with the reason) for tables that have things the designer can't re-create:
  CHECK constraints, UNIQUE column constraints, COLLATE clauses, generated columns, partial or
  expression indexes, indexes with `DESC` or `COLLATE` columns, `DEFERRABLE` foreign keys, `MATCH`
  clauses, `ON CONFLICT` clauses, `WITHOUT ROWID` or `STRICT`. Make those changes in the SQL editor.
- A rebuild copies each row's rowid too when the table has no INTEGER PRIMARY KEY, so rowids don't
  get renumbered (an FTS index with `content_rowid`, or an app, may rely on them).
- Defaults that are expressions are written in parentheses (`DEFAULT (datetime('now'))`), as SQLite
  requires; numbers, quoted strings and words like `CURRENT_TIMESTAMP` are written as they are.
- Virtual tables (FTS5, R*Tree…) and the tables SQLite keeps their data in (`docs_data`,
  `docs_config`…) are shown in the diagram but locked in the designer: they can't be changed, renamed
  or dropped there.
- Names of tables and columns are compared without case, as SQLite does: a key written
  `REFERENCES Users(ID)` is shown as pointing at `users.id`.
- Auto increment means `INTEGER PRIMARY KEY AUTOINCREMENT`, so it's only allowed on a single INTEGER
  primary key. (Any INTEGER PRIMARY KEY is filled in by SQLite anyway.)
- Applying is refused while a transaction is open in a SQL tab of the same connection, and for files
  opened read-only.

## Limits

- Table comments, column character sets, CHECK constraints, triggers, partitions and table options
  (engine, row format) aren't edited by the designer; they're kept as they are unless a SQLite rebuild
  is needed (see above).
- SQLite indexes with `DESC` or `COLLATE` columns lose those clauses if you rename or change the
  index itself in the designer (it's dropped and created again from its column names).
- Index prefix lengths (`name(10)`) and functional index parts aren't shown; such indexes are kept
  unless you change them, and recreating one by hand in the designer loses the prefix.
- SQLite tables in attached databases (other than `main`) are handled, but their triggers are
  re-created without the schema name after a rebuild.
- Swapping the names of two tables in one Apply isn't supported.
- The designer doesn't edit views, routines or events.
