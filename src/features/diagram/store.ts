import { invoke } from "@tauri-apps/api/core";
import type { Column, ForeignKey, Index, SchemaModel, Table } from "./api";
import type { Point } from "./layout";
import { tabClosedHooks } from "../../lib/workspace";

/**
 * Per-tab diagram state, kept outside React: only the active tab is mounted, so switching
 * tabs must not throw away the designed model, its undo history or the view.
 */

/** A table on the canvas; `key` stays the same when the table is renamed in the designer. */
export interface DTable extends Table {
  key: string;
}

export interface View {
  x: number;
  y: number;
  k: number;
}

export interface DiagramState {
  status: "loading" | "ready" | "error";
  error: string | null;
  /** As loaded from the database. */
  loaded: SchemaModel | null;
  /** What the canvas shows: the loaded tables (ER) or the design. */
  tables: DTable[];
  /** The design as it started (unchanged tables keep their identity, so changes are cheap to spot). */
  base: DTable[];
  past: DTable[][];
  future: DTable[][];
  /** Typing in one field becomes one undo step. */
  coalesce: { key: string; at: number } | null;
  positions: Map<string, Point>;
  view: View | null;
  selected: string | null;
  /**
   * The tables drawn, by key; `null` = all. Big databases start with a few chosen tables so the
   * diagram stays readable. Tables added in the designer are always drawn.
   */
  shown: Set<string> | null;
  /** The table picker (left panel) is open. */
  picker: boolean;
  /** `shown` was set up after the first load (saved choice, or the default for big databases). */
  shownReady: boolean;
  /** Bumped on every change (for useSyncExternalStore). */
  version: number;
}

const states = new Map<string, DiagramState>();
const listeners = new Map<string, Set<() => void>>();

tabClosedHooks.add((id) => {
  states.delete(id);
  listeners.delete(id);
});

export function getState(tabId: string): DiagramState {
  let s = states.get(tabId);
  if (!s) {
    s = {
      status: "loading",
      error: null,
      loaded: null,
      tables: [],
      base: [],
      past: [],
      future: [],
      coalesce: null,
      positions: new Map(),
      view: null,
      selected: null,
      shown: null,
      picker: false,
      shownReady: false,
      version: 0,
    };
    states.set(tabId, s);
  }
  return s;
}

export function update(tabId: string, patch: Partial<DiagramState>) {
  const s = getState(tabId);
  Object.assign(s, patch);
  s.version++;
  for (const l of listeners.get(tabId) ?? []) l();
}

export function subscribe(tabId: string, l: () => void) {
  let set = listeners.get(tabId);
  if (!set) listeners.set(tabId, (set = new Set()));
  set.add(l);
  return () => {
    set.delete(l);
  };
}

/** The loaded model as canvas tables. In the designer each remembers its loaded names. */
export function fromLoaded(model: SchemaModel, design: boolean): DTable[] {
  return model.tables.map((t) => ({
    ...t,
    key: `t:${t.name}`,
    original: design ? t.name : null,
    columns: t.columns.map((c) => ({ ...c, original: design ? c.name : null })),
  }));
}

/** The design as the Rust side expects it (without the canvas keys). */
export function toModel(tables: DTable[]): SchemaModel {
  return { tables: tables.map(({ key: _key, ...t }) => t), notes: [] };
}

// ---------- undo / redo ----------

/** Replace the design with `next` as one undo step (or merge into the last one while typing in the same field). */
export function commit(tabId: string, next: DTable[], coalesceKey?: string) {
  const s = getState(tabId);
  const now = Date.now();
  const merge = coalesceKey && s.coalesce?.key === coalesceKey && now - s.coalesce.at < 1500;
  update(tabId, {
    tables: next,
    past: merge ? s.past : [...s.past.slice(-199), s.tables],
    future: [],
    coalesce: coalesceKey ? { key: coalesceKey, at: now } : null,
  });
}

export function undo(tabId: string) {
  const s = getState(tabId);
  const prev = s.past[s.past.length - 1];
  if (!prev) return;
  update(tabId, { tables: prev, past: s.past.slice(0, -1), future: [s.tables, ...s.future], coalesce: null, selected: keepSelection(prev, s.selected) });
}

export function redo(tabId: string) {
  const s = getState(tabId);
  const next = s.future[0];
  if (!next) return;
  update(tabId, { tables: next, past: [...s.past, s.tables], future: s.future.slice(1), coalesce: null, selected: keepSelection(next, s.selected) });
}

function keepSelection(tables: DTable[], selected: string | null) {
  return selected && tables.some((t) => t.key === selected) ? selected : null;
}

// ---------- design edits (pure: they return a new table list) ----------

let keyCounter = 0;

function uniqueName(base: string, taken: string[]) {
  const lower = new Set(taken.map((n) => n.toLowerCase()));
  if (!lower.has(base.toLowerCase())) return base;
  for (let i = 2; ; i++) if (!lower.has(`${base}_${i}`.toLowerCase())) return `${base}_${i}`;
}

export function newColumn(dialect: "mysql" | "sqlite", taken: string[]): Column {
  return {
    name: uniqueName("column", taken),
    typeName: dialect === "sqlite" ? "TEXT" : "varchar(255)",
    nullable: true,
    default: null,
    primaryKey: false,
    autoIncrement: false,
    comment: null,
    extra: null,
    locked: null,
    original: null,
  };
}

export function addTable(tables: DTable[], dialect: "mysql" | "sqlite"): { tables: DTable[]; key: string } {
  const key = `new:${++keyCounter}:${Date.now()}`;
  const id: Column = {
    ...newColumn(dialect, []),
    name: "id",
    typeName: dialect === "sqlite" ? "INTEGER" : "int",
    nullable: false,
    primaryKey: true,
    autoIncrement: true,
  };
  const table: DTable = {
    key,
    name: uniqueName("new_table", tables.map((t) => t.name)),
    kind: "table",
    columns: [id],
    primaryKey: ["id"],
    foreignKeys: [],
    indexes: [],
    comment: null,
    rebuildBlocker: null,
    triggers: [],
    locked: null,
    original: null,
  };
  return { tables: [...tables, table], key };
}

function mapTable(tables: DTable[], key: string, f: (t: DTable) => DTable) {
  return tables.map((t) => (t.key === key ? f(t) : t));
}

/** Whether `name` is taken by another item in `items` (names compare without case). */
function nameTaken(items: { name: string }[], name: string, self: { name: string }) {
  const lower = name.toLowerCase();
  return items.some((x) => x !== self && x.name.toLowerCase() === lower);
}

/**
 * Rename a table and the keys that point at it. Returns `tables` itself (no change) when another
 * table already has the name: references are rewritten by name, so two tables sharing a name,
 * even for one keystroke, would let the next rename re-point the other table's keys.
 */
export function renameTable(tables: DTable[], key: string, name: string): DTable[] {
  const table = tables.find((t) => t.key === key);
  if (!table || nameTaken(tables, name, table)) return tables;
  const old = table.name;
  return tables.map((t) => {
    const self = t.key === key ? { ...t, name } : t;
    if (!t.foreignKeys.some((f) => f.refTable === old)) return self;
    return { ...self, foreignKeys: t.foreignKeys.map((f) => (f.refTable === old ? { ...f, refTable: name } : f)) };
  });
}

export function deleteTable(tables: DTable[], key: string): DTable[] {
  const name = tables.find((t) => t.key === key)?.name;
  return tables
    .filter((t) => t.key !== key)
    .map((t) => (t.foreignKeys.some((f) => f.refTable === name) ? { ...t, foreignKeys: t.foreignKeys.filter((f) => f.refTable !== name) } : t));
}

/**
 * Change a column; a rename also updates the keys and indexes that use it. A rename to a name
 * another column of the table already has returns `tables` itself (see renameTable).
 */
export function updateColumn(tables: DTable[], key: string, index: number, patch: Partial<Column>): DTable[] {
  const table = tables.find((t) => t.key === key);
  const col = table?.columns[index];
  if (!table || !col) return tables;
  const next = { ...col, ...patch };
  const renamed = patch.name !== undefined && patch.name !== col.name;
  if (renamed && nameTaken(table.columns, next.name, col)) return tables;
  const ren = (n: string) => (renamed && n === col.name ? next.name : n);
  return tables.map((t) => {
    if (t.key === key) {
      let primaryKey = t.primaryKey.map(ren);
      if (patch.primaryKey !== undefined && patch.primaryKey !== col.primaryKey) {
        primaryKey = patch.primaryKey ? [...primaryKey, next.name] : primaryKey.filter((n) => n !== next.name);
      }
      if (patch.primaryKey === true) next.nullable = false;
      return {
        ...t,
        columns: t.columns.map((c, i) => (i === index ? next : c)),
        primaryKey,
        indexes: t.indexes.map((ix) => ({ ...ix, columns: ix.columns.map(ren) })),
        foreignKeys: t.foreignKeys.map((f) => ({
          ...f,
          columns: f.columns.map(ren),
          refColumns: f.refTable === t.name ? f.refColumns.map(ren) : f.refColumns,
        })),
      };
    }
    if (!renamed || !t.foreignKeys.some((f) => f.refTable === table.name)) return t;
    return { ...t, foreignKeys: t.foreignKeys.map((f) => (f.refTable === table.name ? { ...f, refColumns: f.refColumns.map(ren) } : f)) };
  });
}

export function addColumn(tables: DTable[], key: string, dialect: "mysql" | "sqlite"): DTable[] {
  return mapTable(tables, key, (t) => ({ ...t, columns: [...t.columns, newColumn(dialect, t.columns.map((c) => c.name))] }));
}

export function removeColumn(tables: DTable[], key: string, index: number): DTable[] {
  const table = tables.find((t) => t.key === key);
  const name = table?.columns[index]?.name;
  if (!table || name === undefined) return tables;
  return tables.map((t) => {
    if (t.key === key) {
      return {
        ...t,
        columns: t.columns.filter((_, i) => i !== index),
        primaryKey: t.primaryKey.filter((n) => n !== name),
        indexes: t.indexes.map((ix) => ({ ...ix, columns: ix.columns.filter((c) => c !== name) })).filter((ix) => ix.columns.length > 0),
        foreignKeys: t.foreignKeys.filter((f) => !f.columns.includes(name) && !(f.refTable === t.name && f.refColumns.includes(name))),
      };
    }
    if (!t.foreignKeys.some((f) => f.refTable === table.name && f.refColumns.includes(name))) return t;
    return { ...t, foreignKeys: t.foreignKeys.filter((f) => !(f.refTable === table.name && f.refColumns.includes(name))) };
  });
}

export function moveColumn(tables: DTable[], key: string, index: number, to: number): DTable[] {
  return mapTable(tables, key, (t) => {
    if (to < 0 || to >= t.columns.length) return t;
    const columns = [...t.columns];
    const [c] = columns.splice(index, 1);
    columns.splice(to, 0, c);
    return { ...t, columns };
  });
}

export function setIndexes(tables: DTable[], key: string, indexes: Index[]): DTable[] {
  return mapTable(tables, key, (t) => ({ ...t, indexes }));
}

export function setForeignKeys(tables: DTable[], key: string, foreignKeys: ForeignKey[]): DTable[] {
  return mapTable(tables, key, (t) => ({ ...t, foreignKeys }));
}

export function newIndexName(t: Table, columns: string[], unique: boolean) {
  const taken = t.indexes.map((i) => i.name);
  return uniqueName(`${t.name}_${columns.join("_") || "idx"}_${unique ? "uq" : "idx"}`.slice(0, 60), taken);
}

export function newForeignKeyName(tables: Table[], t: Table, column: string) {
  const taken = tables.flatMap((x) => x.foreignKeys.map((f) => f.name));
  return uniqueName(`fk_${t.name}_${column}`.slice(0, 60), taken);
}

// ---------- saved positions (per connection, per database) ----------

type SavedFile = Record<string, Record<string, [number, number]>>;
const files = new Map<string, SavedFile>();
const timers = new Map<string, number>();

function stateName(connectionId: string) {
  return `diagram-${connectionId.replace(/[^A-Za-z0-9_-]/g, "_")}`.slice(0, 80);
}

async function readFile(connectionId: string): Promise<SavedFile> {
  const cached = files.get(connectionId);
  if (cached) return cached;
  let parsed: SavedFile = {};
  try {
    const text = await invoke<string | null>("state_read", { name: stateName(connectionId) });
    if (text) parsed = JSON.parse(text) as SavedFile;
  } catch {
    /* start fresh */
  }
  files.set(connectionId, parsed);
  return parsed;
}

/** Saved positions of a database's tables, by table name. */
export async function loadPositions(connectionId: string, database: string): Promise<Map<string, Point>> {
  const file = await readFile(connectionId);
  const out = new Map<string, Point>();
  for (const [name, [x, y]] of Object.entries(file[database] ?? {})) out.set(name, { x, y });
  return out;
}

/** Remember positions (by table name) a moment after the last move. */
export function savePositions(connectionId: string, database: string, byName: Map<string, Point>) {
  void readFile(connectionId).then((file) => {
    const entry: Record<string, [number, number]> = {};
    for (const [name, p] of byName) entry[name] = [Math.round(p.x), Math.round(p.y)];
    // Merge: tables not on the canvas right now (e.g. deleted in the designer) keep their spot.
    file[database] = { ...file[database], ...entry };
    window.clearTimeout(timers.get(connectionId));
    timers.set(
      connectionId,
      window.setTimeout(() => {
        invoke("state_write", { name: stateName(connectionId), contents: JSON.stringify(file) }).catch((err) =>
          console.error("Could not save diagram positions", err),
        );
      }, 700),
    );
  });
}

/** The given tables and every table one foreign key away from them (either direction). */
export function withRelated(tables: DTable[], keys: Iterable<string>): Set<string> {
  const out = new Set(keys);
  const byName = new Map(tables.map((t) => [t.name.toLowerCase(), t.key]));
  const start = new Set(out);
  for (const t of tables) {
    for (const fk of t.foreignKeys) {
      const target = byName.get(fk.refTable.toLowerCase());
      if (!target) continue;
      if (start.has(t.key)) out.add(target);
      if (start.has(target)) out.add(t.key);
    }
  }
  return out;
}

/** How many tables each table is linked to by foreign keys (either direction). */
export function relationCounts(tables: DTable[]): Map<string, number> {
  const byName = new Map(tables.map((t) => [t.name.toLowerCase(), t.key]));
  const sets = new Map<string, Set<string>>();
  const add = (a: string, b: string) => {
    if (a === b) return;
    let s = sets.get(a);
    if (!s) sets.set(a, (s = new Set()));
    s.add(b);
  };
  for (const t of tables) {
    for (const fk of t.foreignKeys) {
      const target = byName.get(fk.refTable.toLowerCase());
      if (!target) continue;
      add(t.key, target);
      add(target, t.key);
    }
  }
  return new Map([...sets].map(([k, s]) => [k, s.size]));
}

// ---------- chosen tables (per connection, per database) ----------

type ShownFile = Record<string, string[] | null>;
const shownFiles = new Map<string, ShownFile>();

function shownName(connectionId: string) {
  return `diagram-tables-${connectionId.replace(/[^A-Za-z0-9_-]/g, "_")}`.slice(0, 80);
}

async function readShown(connectionId: string): Promise<ShownFile> {
  const cached = shownFiles.get(connectionId);
  if (cached) return cached;
  let parsed: ShownFile = {};
  try {
    const text = await invoke<string | null>("state_read", { name: shownName(connectionId) });
    if (text) parsed = JSON.parse(text) as ShownFile;
  } catch {
    /* start fresh */
  }
  shownFiles.set(connectionId, parsed);
  return parsed;
}

/** The tables chosen for a database's diagram, by name; `undefined` = never chosen, `null` = all. */
export async function loadShown(connectionId: string, database: string): Promise<string[] | null | undefined> {
  const file = await readShown(connectionId);
  return database in file ? file[database] : undefined;
}

export function saveShown(connectionId: string, database: string, names: string[] | null) {
  void readShown(connectionId).then((file) => {
    file[database] = names;
    invoke("state_write", { name: shownName(connectionId), contents: JSON.stringify(file) }).catch((err) =>
      console.error("Could not save the diagram's tables", err),
    );
  });
}
