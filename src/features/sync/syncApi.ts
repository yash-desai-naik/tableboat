import { invoke } from "@tauri-apps/api/core";
import type { Connection, ServerInfo } from "../../lib/connections";

/** Mirrors src-tauri/src/cmd_sync.rs and db/sync.rs. */

/** A connection opened for the Sync dialog (its own session, closed with the dialog). */
export interface SyncEnd {
  sessionId: string;
  connection: Connection;
  server: ServerInfo;
  /** Local destinations (a SQLite file, or a server on localhost tagged Local) don't need Danger mode. */
  local: boolean;
  databases: string[];
}

export interface Target {
  name: string;
  /** host:port, or the SQLite file. */
  place: string;
  database: string;
  color: string;
  tag: string | null;
  local: boolean;
}

export interface Counts {
  insert: number;
  update: number;
  delete: number;
  unchanged: number;
  sourceRows: number;
  destRows: number;
}

export interface SampleValue {
  column: string;
  /** Missing for an inserted row; null is SQL NULL. */
  before?: string | null;
  /** Missing for a deleted row. */
  after?: string | null;
}

export interface Sample {
  key: (string | null)[];
  values: SampleValue[];
}

export interface TablePlan {
  table: string;
  /** The table's name in the destination. */
  destTable: string;
  status: "sync" | "create" | "refused";
  reason: string | null;
  warnings: string[];
  keys: string[];
  counts: Counts;
  bigDelete: boolean;
  exact: boolean;
  samples: { insert: Sample[]; update: Sample[]; delete: Sample[] };
}

export interface Plan {
  planId: string;
  source: Target;
  destination: Target;
  tables: TablePlan[];
}

export interface TableResult {
  table: string;
  created: boolean;
  counts: Counts;
}

export interface ApplyResult {
  tables: TableResult[];
  backup: string | null;
  historyError: string | null;
}

export interface SyncProgress {
  runId: string;
  phase: "plan" | "apply";
  table: string;
  index: number;
  tables: number;
  rows: number;
}

export const syncApi = {
  open: (id: string, password?: string) => invoke<SyncEnd>("sync_open", { id, password }),
  close: (sessionId: string) => invoke<void>("sync_close", { sessionId }),
  plan: (request: {
    runId: string;
    sourceSession: string;
    sourceDatabase: string;
    destSession: string;
    destDatabase: string;
    tables: string[];
    createMissing: boolean;
  }) => invoke<Plan>("sync_plan", { request }),
  apply: (request: {
    runId: string;
    planId: string;
    danger: boolean;
    confirm: string | null;
    backup: boolean;
    allowBigDeletes: boolean;
  }) => invoke<ApplyResult>("sync_apply", { request }),
  cancel: (runId: string) => invoke<void>("sync_cancel", { runId }),
  openBackups: () => invoke<void>("sync_open_backups"),
};

/** MySQL and MariaDB sync with each other; SQLite with SQLite. */
export function syncFamily(engine: string): "mysql" | "sqlite" | null {
  if (engine === "mysql" || engine === "mariadb") return "mysql";
  if (engine === "sqlite") return "sqlite";
  return null;
}
