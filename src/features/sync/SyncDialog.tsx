import type { SessionInfo } from "../../lib/connections";
import { Dialog } from "../../shell/Dialog";
import type { FeatureRequest } from "../host";

/** Placeholder: the sync feature is built here. */
export function SyncDialog({ request, onClose }: { info: SessionInfo; request: Extract<FeatureRequest, { kind: "sync" }>; onClose: () => void }) {
  return (
    <Dialog title="Sync" onClose={onClose}>
      <div className="results-note">Not built yet ({JSON.stringify(request)}).</div>
    </Dialog>
  );
}
