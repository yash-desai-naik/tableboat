import type { SessionInfo } from "../../lib/connections";
import { Dialog } from "../../shell/Dialog";
import type { FeatureRequest } from "../host";

/** Placeholder: the backup feature is built here. */
export function BackupDialog({ request, onClose }: { info: SessionInfo; request: Extract<FeatureRequest, { kind: "backup" }>; onClose: () => void }) {
  return (
    <Dialog title="Backup" onClose={onClose}>
      <div className="results-note">Not built yet ({JSON.stringify(request)}).</div>
    </Dialog>
  );
}
