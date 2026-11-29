import { invoke } from "@tauri-apps/api/core";

/** The schema model shared with the Rust side (src-tauri/src/db/schema.rs). */

export interface Column {
  name: string;
  typeName: string;
  nullable: boolean;
  /** An SQL expression ('text', 0, CURRENT_TIMESTAMP), or null for none. */
  default: string | null;
  primaryKey: boolean;
  autoIncrement: boolean;
  comment: string | null;
  /** MySQL clauses kept when the column is re-stated (ON UPDATE …, COLLATE …). */
  extra: string | null;
  /** Why the designer can't change this column. */
  locked: string | null;
  /** Designer: the column's loaded name; null for a new column. */
  original: string | null;
}

export interface ForeignKey {
  name: string;
  columns: string[];
  refTable: string;
  refColumns: string[];
  onDelete: string;
  onUpdate: string;
}

export interface Index {
  name: string;
  columns: string[];
  unique: boolean;
  kind: string | null;
}

export interface Table {
  name: string;
  kind: "table" | "view";
  columns: Column[];
  primaryKey: string[];
  foreignKeys: ForeignKey[];
  indexes: Index[];
  comment: string | null;
  rebuildBlocker: string | null;
  triggers: string[];
  /** Why the designer can't change, rename or drop this table (SQLite virtual tables). */
  locked: string | null;
  original: string | null;
}

export interface SchemaModel {
  tables: Table[];
  notes: string[];
}

export interface Plan {
  statements: string[];
  warnings: string[];
  errors: string[];
}

export interface ApplyResult {
  executed: number;
  failed: { index: number; statement: string; error: string } | null;
  rolledBack: boolean;
}

export const schemaApi = {
  load: (sessionId: string, database: string) => invoke<SchemaModel>("schema_load", { sessionId, database }),
  plan: (sessionId: string, database: string, before: SchemaModel, after: SchemaModel) =>
    invoke<Plan>("schema_plan", { sessionId, database, before, after }),
  /** Runs the confirmed statements; refused when the database is no longer `before`. */
  apply: (sessionId: string, database: string, before: SchemaModel, after: SchemaModel, statements: string[]) =>
    invoke<ApplyResult>("schema_apply", { sessionId, database, before, after, statements }),
  saveText: (path: string, text: string) => invoke<void>("schema_save_file", { path, text, base64: null }),
  saveBase64: (path: string, base64: string) => invoke<void>("schema_save_file", { path, text: null, base64 }),
};

export type Dialect = "mysql" | "sqlite" | "mongodb";

export function dialectFor(engine: string): Dialect {
  return engine === "sqlite" ? "sqlite" : engine === "mongodb" ? "mongodb" : "mysql";
}

/** Suggestions for the type field (free text is allowed too). */
export const TYPES: Record<"mysql" | "sqlite", string[]> = {
  mysql: [
    "int",
    "int unsigned",
    "bigint",
    "bigint unsigned",
    "smallint",
    "tinyint",
    "tinyint(1)",
    "decimal(10,2)",
    "float",
    "double",
    "varchar(255)",
    "varchar(100)",
    "char(36)",
    "text",
    "mediumtext",
    "longtext",
    "json",
    "date",
    "datetime",
    "timestamp",
    "time",
    "year",
    "blob",
    "longblob",
    "binary(16)",
    "enum('a','b')",
  ],
  sqlite: ["INTEGER", "TEXT", "REAL", "NUMERIC", "BLOB", "BOOLEAN", "DATE", "DATETIME", "VARCHAR(255)"],
};

export const FK_ACTIONS = ["NO ACTION", "RESTRICT", "CASCADE", "SET NULL", "SET DEFAULT"];
