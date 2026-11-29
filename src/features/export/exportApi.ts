import { invoke } from "@tauri-apps/api/core";

/** Mirrors `ExportFormat` in src-tauri/src/db/export.rs. */
export type ExportFormat =
  | "sql-script"
  | "csv"
  | "json"
  | "json-lines"
  | "markdown"
  | "xlsx"
  | "insert"
  | "mongo-json"
  | "mongo-json-lines"
  | "mongo-csv"
  | "mongo-shell";

export interface ExportOptions {
  format: ExportFormat;
  tables: string[];
  /** The file (one-file formats, or a single table), otherwise the folder. */
  path: string;
  structure: boolean;
  data: boolean;
  dropExisting: boolean;
  routines: boolean;
  batchSize: number;
  header: boolean;
  delimiter: string;
  canonical: boolean;
}

export interface ExportTarget {
  table: string | null;
  path: string;
  exists: boolean;
}

export interface ExportedFile {
  table: string | null;
  path: string;
  rows: number;
  truncated: boolean;
}

export interface ExportSummary {
  path: string;
  folder: boolean;
  files: ExportedFile[];
  tables: number;
  rows: number;
  notes: string[];
}

/** The `export:progress` event. */
export interface ExportProgress {
  jobId: string;
  table: string;
  index: number;
  count: number;
  rows: number;
  done: boolean;
}

/** The error text of a cancelled export (`CANCELLED` in export.rs). */
export const CANCELLED = "Export cancelled.";

export interface FormatInfo {
  id: ExportFormat;
  label: string;
  ext: string;
  /** Everything in one file (otherwise one file per table). */
  oneFile: boolean;
  hint: string;
}

export const SQL_FORMATS: FormatInfo[] = [
  { id: "sql-script", label: "SQL script", ext: "sql", oneFile: true, hint: "CREATE and INSERT statements in one file, to load into another database." },
  { id: "csv", label: "CSV", ext: "csv", oneFile: false, hint: "One file per table. Opens in Excel and Numbers." },
  { id: "json", label: "JSON", ext: "json", oneFile: false, hint: "One file per table: an array of row objects." },
  { id: "json-lines", label: "JSON Lines", ext: "jsonl", oneFile: false, hint: "One file per table, one JSON object per line." },
  { id: "markdown", label: "Markdown", ext: "md", oneFile: false, hint: "One table per file, for notes and documentation." },
  { id: "xlsx", label: "Excel workbook", ext: "xlsx", oneFile: true, hint: "One workbook with a sheet per table." },
  { id: "insert", label: "SQL INSERT statements", ext: "sql", oneFile: false, hint: "One file per table, only the rows (no CREATE)." },
];

export const MONGO_FORMATS: FormatInfo[] = [
  { id: "mongo-json", label: "Extended JSON array", ext: "json", oneFile: false, hint: "One file per collection; mongoimport --jsonArray reads it." },
  { id: "mongo-json-lines", label: "JSON Lines", ext: "jsonl", oneFile: false, hint: "One document per line per collection; mongoimport reads it." },
  { id: "mongo-csv", label: "CSV", ext: "csv", oneFile: false, hint: "One file per collection; nested fields become dotted columns (address.city)." },
  { id: "mongo-shell", label: "mongosh script", ext: "js", oneFile: true, hint: "insertMany statements for every collection, to paste into mongosh." },
];

export function newJobId() {
  return `export-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
}

export const exportApi = {
  targets: (options: ExportOptions) => invoke<ExportTarget[]>("export_targets", { options }),
  run: (sessionId: string, jobId: string, database: string, options: ExportOptions) =>
    invoke<ExportSummary>("export_run", { sessionId, jobId, database, options }),
  cancel: (jobId: string) => invoke<boolean>("export_cancel", { jobId }),
  reveal: (path: string) => invoke<void>("export_reveal", { path }),
};
