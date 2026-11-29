import type { SessionInfo } from "../../lib/connections";
import type { DiagramTab } from "../../lib/workspace";

/** Placeholder: the ER diagram (mode "er") and the schema designer (mode "design") share this canvas. */
export function DiagramView({ tab }: { info: SessionInfo; tab: DiagramTab }) {
  return <div className="results-note">Diagram for {tab.database} ({tab.mode}) – not built yet.</div>;
}
