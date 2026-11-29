import type { SessionInfo } from "../../lib/connections";
import { Dialog } from "../../shell/Dialog";
import type { FeatureRequest } from "../host";

/** Placeholder: the export feature is built here. */
export function ExportDialog({ request, onClose }: { info: SessionInfo; request: Extract<FeatureRequest, { kind: "export" }>; onClose: () => void }) {
  return (
    <Dialog title="Export" onClose={onClose}>
      <div className="results-note">Not built yet ({JSON.stringify(request)}).</div>
    </Dialog>
  );
}
