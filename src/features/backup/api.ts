import { invoke } from "@tauri-apps/api/core";

/** Mirrors src-tauri/src/db/backup.rs */
export type Schedule =
  | { kind: "daily"; time: string }
  | { kind: "hourly"; every: number; start: string }
  | { kind: "weekly"; days: number[]; time: string };

export interface Job {
  id: string;
  name: string;
  connectionId: string;
  databases: string[];
  /** Empty = all. */
  tables: string[];
  includeData: boolean;
  schedule: Schedule;
  /** Empty = the default folder. */
  folder: string;
  pattern: string;
  gzip: boolean;
  /** 0 = keep all. */
  keep: number;
  enabled: boolean;
  osEntry?: string | null;
}

export interface BackupFile {
  database: string;
  path: string;
  at: number;
  size: number;
}

export interface RunState {
  lastRun: number | null;
  lastOk: boolean | null;
  lastMessage: string | null;
  lastSize: number | null;
  files: BackupFile[];
}

export interface JobView {
  job: Job;
  state: RunState;
  connectionName: string;
  problem: string | null;
  folder: string;
}

export interface BackupList {
  jobs: JobView[];
  scheduler: "windows" | "macos" | "none";
  defaultBase: string;
  logPath: string;
}

export interface RunOutcome {
  ok: boolean;
  message: string;
  files: BackupFile[];
  size: number;
  removed: number;
}

export const DEFAULT_PATTERN = "{database}_{timestamp}";

export const backupApi = {
  list: () => invoke<BackupList>("backup_list"),
  save: (job: Job) => invoke<{ id: string; note: string | null }>("backup_save", { job }),
  remove: (id: string) => invoke<string | null>("backup_delete", { id }),
  run: (id: string) => invoke<RunOutcome>("backup_run", { id }),
  openFolder: (id: string) => invoke<void>("backup_open_folder", { id }),
  log: () => invoke<string>("backup_log"),
};

export const DAYS = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

function parseTime(t: string): [number, number] {
  const [h, m] = t.split(":").map((x) => parseInt(x, 10));
  return [Number.isFinite(h) ? h : 0, Number.isFinite(m) ? m : 0];
}

export function describeSchedule(s: Schedule): string {
  switch (s.kind) {
    case "daily":
      return `Daily at ${s.time}`;
    case "hourly":
      return `Every ${s.every} hour${s.every === 1 ? "" : "s"}`;
    case "weekly":
      return `${s.days.map((d) => DAYS[d]).join(", ")} at ${s.time}`;
  }
}

/**
 * When the OS scheduler next starts the job, in local time (as Task Scheduler and launchd count
 * it). Hourly jobs repeat from the start time on 1 Jan 2025, like the Windows task does.
 */
export function nextRun(s: Schedule, now = new Date()): Date | null {
  if (s.kind === "hourly") {
    const [h, m] = parseTime(s.start);
    const first = new Date(2025, 0, 1, h, m).getTime();
    const step = Math.max(1, s.every) * 3600_000;
    const k = Math.max(0, Math.floor((now.getTime() - first) / step) + 1);
    return new Date(first + k * step);
  }
  const [h, m] = parseTime(s.time);
  for (let i = 0; i <= 7; i++) {
    const d = new Date(now.getFullYear(), now.getMonth(), now.getDate() + i, h, m);
    if (d <= now) continue;
    if (s.kind === "daily" || s.days.includes(d.getDay())) return d;
  }
  return null;
}

/** "Today 02:30", "Tomorrow 02:30", "Mon 3 Dec 02:30". */
export function whenText(d: Date, now = new Date()): string {
  const time = `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
  const day = (x: Date) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
  const diff = Math.round((day(d) - day(now)) / 86_400_000);
  if (diff === 0) return `Today ${time}`;
  if (diff === 1) return `Tomorrow ${time}`;
  if (diff === -1) return `Yesterday ${time}`;
  return `${DAYS[d.getDay()]} ${d.getDate()} ${d.toLocaleString("en", { month: "short" })} ${time}`;
}

export function humanSize(bytes: number): string {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let v = bytes;
  let u = 0;
  while (v >= 1024 && u < units.length - 1) {
    v /= 1024;
    u++;
  }
  return u === 0 ? `${bytes} B` : `${v.toFixed(1)} ${units[u]}`;
}
