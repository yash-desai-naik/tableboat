# Changelog

All notable changes to Tableboat are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.1] - 2026-11-30

### Added

- **Choose which tables the diagram draws.** Big databases are easier to read a few tables at a
  time. The tables button in the diagram's toolbar opens a list: tick tables, filter and add every
  match, **+ Related** to add the tables linked to the ones drawn, or **Only around** the selected
  table. Find table also finds tables that aren't drawn and adds them. Databases with more than 40
  tables open with the list instead of drawing everything, and the choice is remembered per
  connection and database. Right-click a table in the sidebar and choose **Show in Diagram** to see
  just that table and the tables it's linked to. Works in the schema designer too.

## [0.6.0] - 2026-11-29

### Added

- **Database diagram.** Right-click a database and choose Show Diagram (or find it in the command
  palette under "Database") to see every table and view with its columns. Each foreign key is a line
  between the exact columns, with a crow's foot on the "many" side. Pan, zoom, fit, find a table,
  click one to highlight its relations, double-click to open it, and arrange the cards
  automatically. Card positions are remembered per connection and database. Export saves the
  diagram as SVG or PNG. MySQL, MariaDB and SQLite; MongoDB shows collections with fields sampled
  from their documents. See [docs/DIAGRAM.md](docs/DIAGRAM.md).
- **Schema designer.** Design Schema… opens the same canvas for editing (MySQL, MariaDB and
  SQLite). Add, rename and delete tables; edit columns, indexes and primary keys; drag one column
  onto another to add a foreign key. Undo and redo with Ctrl+Z and Ctrl+Y. The Changes panel shows
  the exact SQL as you edit, with warnings for dropped data, type changes and new NOT NULL columns.
  Open it in a SQL tab, or Apply it: Apply reads the structure again first and runs nothing if it
  changed meanwhile. On SQLite the whole change runs in one transaction and is rolled back on any
  error; changes SQLite can't make in place rebuild the table, or are refused with the reason.
  MySQL runs it in strict mode, so changes that would cut values fail instead.
- **Export tables and databases.** Export Database…, Export Table… and Export View… in the sidebar.
  Tick tables and views, pick a format and a file or folder, and watch the progress; Cancel leaves
  no files behind. MySQL, MariaDB and SQLite: a SQL script (structure, data or both, optional DROP),
  CSV, JSON, JSON Lines, Markdown, Excel (a sheet per table) or INSERT statements. MongoDB: Extended
  JSON, JSON Lines for `mongoimport`, CSV with nested fields as dotted columns, or a mongosh script.
  Rows are written a page at a time, so big tables don't fill memory (Excel workbooks are built in
  memory, so use CSV for very large tables). See
  [docs/EXPORT.md](docs/EXPORT.md).
- **Scheduled backups.** Back up databases on this computer daily, on chosen weekdays, or every few
  hours (Scheduled Backups… in the command palette, or Back Up Regularly… on a database). SQL
  databases are saved as SQL scripts, MongoDB as a JSON file per collection, optionally compressed.
  "Keep the last N" deletes only older backups made by the same job. Windows Task Scheduler or
  macOS launchd runs them, so they run while Tableboat is closed. The list shows each job's last
  result, size and next run, with Run Now and Open Folder. Connections that ask for their password
  every time can't be scheduled. See [docs/BACKUP.md](docs/BACKUP.md).
- **`tb backup`**: `tb backup list`, `tb backup run <job>` and `tb backup log`. `tb backup run` exits
  with code 1 when a backup fails.
- **Sync tables between connections.** Sync Table… / Sync Database… in the sidebar makes destination
  tables match source tables, one way and matched by primary key: missing rows are inserted,
  changed rows updated and extra rows **deleted**. Between MySQL/MariaDB databases or between SQLite
  files. A dry run shows the counts and example rows for each table first; Apply runs in one
  transaction that any error or Cancel rolls back. Foreign keys are off on the destination while it
  runs, so deletes don't cascade into tables you didn't pick.
  - Writing to a **remote** destination needs Danger mode and the destination's name typed exactly,
    and the changed tables are backed up first (if that backup fails, nothing is written). Remote
    means anything except a SQLite file or a server on localhost tagged Local, and anything tagged
    production or live.
  - Big deletes have to be confirmed, and every applied sync is recorded in `sync-history.jsonl`.
    See [docs/SYNC.md](docs/SYNC.md).

### Fixed

- On MySQL 8, columns with an expression default (such as `DEFAULT CURRENT_TIMESTAMP`) were treated
  as computed columns, so edits to them in the grid were never saved.

## [0.5.0] - 2026-11-16

### Added

- **Fit a column to its content.** Double-click a column's border in the results grid header, like
  in Excel: the column widens to show its longest value and its whole header. Double-click again to
  go back to the default width. Works in table tabs and SQL results.

## [0.4.0] - 2026-11-14

### Added

- **macOS.** Tableboat runs on macOS 11 or later on Apple Silicon, from a DMG. Passwords are kept in
  the macOS Keychain, SSH tunnels use the agent in `SSH_AUTH_SOCK` (OpenSSH, 1Password, Secretive…),
  `tb` works in a terminal, and updates install in place. The title bar uses the system's traffic
  lights.
- On macOS, shortcuts use ⌘ instead of Ctrl (⌃⇥ still switches tabs), and the interface says
  "Match macOS" and "macOS Keychain" where it used to say Windows.
- On macOS, use the system's dictation where Windows has its Win+H voice typing button.

## [0.3.1] - 2026-11-14

### Fixed

- The "Used now" label in Settings → Appearance is readable in light themes (it was white text on a
  pale tint).

## [0.3.0] - 2026-11-14

### Added

- **19 colour themes.** Besides Tableboat Light and Dark: Catppuccin Latte and Mocha, Tokyo Night,
  GitHub Light and Dark, One Light and One Dark, Rosé Pine and Rosé Pine Dawn, Gruvbox Light and
  Dark, Kanagawa Wave and Lotus, Nord, Dracula, and High Contrast Light and Dark.
- Pick a light theme and a dark theme in **Settings → Appearance**; "Match Windows" switches
  between them. Cards show each theme in miniature and preview it on the window as you hover.
- Every theme is in the command palette ("Theme: Catppuccin Mocha", "Theme: Next Theme"), and
  `lightTheme` / `darkTheme` work from `tb settings` and Claude.
- Every theme passes contrast rules (text 7:1, hints, links, status and syntax colours 4.5:1),
  checked by a test on every build; faint palette colours are nudged just enough to pass.

### Changed

- Tableboat themes: hint text is easier to read, and primary buttons use a deeper clay so their
  white text is readable. The red close button and error badges use a darker red in dark mode.
- The whole interface, including the SQL editor, grid, document view and Claude pane, now takes
  every colour from the theme.

## [0.2.0] - 2026-11-14

### Added

- **Claude can do what you can do in the app.** In the Claude pane it can now:
  - see what's on screen: the connection, database, open tabs, unsaved edits and results;
  - run any command from the command palette: theme, zoom, tabs, run or format SQL, save or
    discard table edits, disconnect, and more (new palette commands are included automatically);
  - open tables, views and routines in tabs, put SQL into the editor (and run it), and switch
    the database;
  - list databases and objects, show any object's definition, and duplicate connections;
  - check for updates and install one.
- `execute_sql` from Claude runs whole scripts and takes a database.
- Anything that can change data or lose work still asks you first.

### Fixed

- Builds made by GitHub no longer say "with uncommitted changes" in the About box.

## [0.1.0] - 2026-11-14

The first public release: a small, fast database client for Windows, with a command line and
Claude Code built in.

### Highlights

- **MySQL, MariaDB, SQLite and MongoDB** in one light app: about 140 MB of memory with a
  connection open, no CPU use while idle, no Electron and no Node.js at runtime.
- **MongoDB documents as documents:** nesting and every type (`ObjectId`, `ISODate`,
  `NumberLong`, decimals, UUIDs) shown, edited, copied and exported without loss.
- **`tb` command line:** connections, queries, exports, database dumps and Claude, from any
  terminal.
- **Claude Code pane:** ask about your data next to the editor. Claude reads freely, and asks
  before anything that changes data, settings or files.
- **Updates built in:** Tableboat tells you when a new version is out, shows what's new, and
  installs it with one click (signed, verified, then restarts).

### Added

- **Connections**
  - MySQL, MariaDB, SQLite (open or create a file) and MongoDB, including `mongodb+srv://`.
  - SSH tunnels (password, key or agent) with trust-on-first-use host keys, and SSL modes.
  - Passwords stored in Windows Credential Manager, or asked every time.
  - Add a connection by pasting its URL; export and import connection files; colours and tags.
  - Several windows, each on its own connection; the last connection and its tabs come back at
    start-up.
- **Browsing**
  - A searchable sidebar with databases, tables, views, functions, procedures and triggers.
  - Table data a page at a time, sorted on the server; table definitions (`CREATE` statements).
- **SQL editor**
  - Several statements per tab; run the current one or all of them, and cancel.
  - Autocomplete from the schema, a formatter, and `DELIMITER` blocks for procedures.
  - MongoDB queries in mongosh syntax, e.g. `db.users.find({ age: { $gt: 30 } })`.
- **Results**
  - A fast grid that only draws the rows on screen; quick search and sort.
  - Copy and export as CSV, Excel, JSON, Markdown or SQL `INSERT` statements.
  - Edit cells, add, duplicate and delete rows, preview the SQL, and save in one transaction.
  - A JSON view for SQL results; copy one row or all rows as JSON.
- **MongoDB**
  - A Documents view (the default) and a Table view.
  - Edit, duplicate, add and delete whole documents in mongosh syntax; the `_id` is protected.
  - JSON exports in Extended JSON; database dumps in canonical Extended JSON that `mongoimport`
    restores exactly.
- **Claude Code pane** (needs [Claude Code](https://claude.com/claude-code), signed in)
  - One Claude project per connection, with its own notes (`CLAUDE.md`) and chat history.
  - Read-only queries that the database itself enforces; SQL that writes always asks first.
  - Add other connections to a chat with `@`; attach files and images; voice typing.
  - App tools: create, edit, test and delete connections; change settings; export a table or
    query; dump a whole database. Each change asks first and never shows a password.
- **`tb` command line**, installed next to the app and added to your PATH
  - `tb connections`, `tb conn add|edit|rm|test|url|export|import`.
  - `tb databases`, `tb tables`, `tb describe`, `tb query` (also from files and pipes).
  - `tb export` (CSV, Excel, JSON, Markdown, SQL), `tb dump` (whole databases).
  - `tb ask` (Claude in the terminal), `tb open`, `tb settings`, `tb version`.
  - Safety: connections tagged `production` refuse writes unless you confirm; `--read-only`.
- **Updates**
  - A check at start-up and once a day (Settings > Start-up), and "Check for updates" in the
    About box and the command palette.
  - Install and restart, What's new, Later, or Skip this version.
  - Updates are signed; Tableboat verifies the signature before installing, and keeps your tabs.
- Light and dark themes, three densities, zoom, a command palette, and an About box with the
  version, build and data folders.

[Unreleased]: https://github.com/yash-desai-naik/tableboat/compare/v0.6.1...HEAD
[0.6.1]: https://github.com/yash-desai-naik/tableboat/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/yash-desai-naik/tableboat/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/yash-desai-naik/tableboat/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/yash-desai-naik/tableboat/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/yash-desai-naik/tableboat/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/yash-desai-naik/tableboat/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/yash-desai-naik/tableboat/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/yash-desai-naik/tableboat/releases/tag/v0.1.0
