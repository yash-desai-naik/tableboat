import { lazy, Suspense, useSyncExternalStore } from "react";
import type { SessionInfo } from "../lib/connections";

/**
 * One place that opens the feature dialogs (export, sync, backup) from anywhere: the sidebar,
 * the command palette, a toolbar. Each dialog lives in its own folder and is loaded on first use.
 */
export type FeatureRequest =
  /** Export a whole database, or the given tables/collections, to a file or folder. */
  | { kind: "export"; database: string; tables?: string[] }
  /** Sync tables between two connections. Prefills the current connection as the source. */
  | { kind: "sync"; database?: string; tables?: string[] }
  /** Scheduled local backups (list, add, run now). Prefills the current database. */
  | { kind: "backup"; database?: string };

let current: FeatureRequest | null = null;
const listeners = new Set<() => void>();
function set(next: FeatureRequest | null) {
  current = next;
  for (const l of listeners) l();
}

export function openFeature(request: FeatureRequest) {
  set(request);
}

export function closeFeature() {
  set(null);
}

const ExportDialog = lazy(() => import("./export/ExportDialog").then((m) => ({ default: m.ExportDialog })));
const SyncDialog = lazy(() => import("./sync/SyncDialog").then((m) => ({ default: m.SyncDialog })));
const BackupDialog = lazy(() => import("./backup/BackupDialog").then((m) => ({ default: m.BackupDialog })));

/** Mounted once in the connected window. */
export function FeatureHost({ info }: { info: SessionInfo }) {
  const req = useSyncExternalStore(
    (l) => {
      listeners.add(l);
      return () => {
        listeners.delete(l);
      };
    },
    () => current,
  );
  if (!req) return null;
  return (
    <Suspense fallback={null}>
      {req.kind === "export" && <ExportDialog info={info} request={req} onClose={closeFeature} />}
      {req.kind === "sync" && <SyncDialog info={info} request={req} onClose={closeFeature} />}
      {req.kind === "backup" && <BackupDialog info={info} request={req} onClose={closeFeature} />}
    </Suspense>
  );
}
