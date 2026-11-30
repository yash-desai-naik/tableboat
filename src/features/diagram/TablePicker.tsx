import { useMemo, useState } from "react";
import { relationCounts, withRelated, type DTable } from "./store";

interface Props {
  tables: DTable[];
  /** The drawn tables by key; `null` = all. */
  shown: Set<string> | null;
  selected: string | null;
  noun: string;
  /** `arrange`: lay the chosen tables out again (bulk changes). */
  onChange: (next: Set<string> | null, arrange: boolean) => void;
  onClose: () => void;
}

/** Left panel: choose which tables the diagram draws, so a big database stays readable. */
export function TablePicker({ tables, shown, selected, noun, onChange, onClose }: Props) {
  const [filter, setFilter] = useState("");
  const counts = useMemo(() => relationCounts(tables), [tables]);
  const sorted = useMemo(() => [...tables].sort((a, b) => a.name.localeCompare(b.name)), [tables]);
  const q = filter.trim().toLowerCase();
  const listed = q ? sorted.filter((t) => t.name.toLowerCase().includes(q)) : sorted;
  const isShown = (key: string) => !shown || shown.has(key);
  const current = () => shown ?? new Set(tables.map((t) => t.key));
  const shownCount = shown ? shown.size : tables.length;
  const selectedTable = selected ? tables.find((t) => t.key === selected) : undefined;

  const toggle = (key: string) => {
    const next = new Set(current());
    if (next.has(key)) next.delete(key);
    else next.add(key);
    onChange(next, false);
  };

  return (
    <aside className="dg-picker">
      <div className="dg-insp-head">
        <span className="dg-insp-title">
          {shownCount} of {tables.length} {noun}
        </span>
        <span className="spacer" />
        <button className="icon-btn small" title="Close" onClick={onClose}>
          ×
        </button>
      </div>
      <div className="dg-picker-tools">
        <input
          className="input"
          placeholder={`Filter ${noun}`}
          value={filter}
          spellCheck={false}
          autoFocus
          onChange={(e) => setFilter(e.target.value)}
          onKeyDown={(e) => e.key === "Escape" && setFilter("")}
        />
        <div className="dg-picker-actions">
          {q ? (
            <>
              <button className="link-btn" title={`Draw every ${noun.replace(/s$/, "")} that matches the filter too`} onClick={() => onChange(new Set([...current(), ...listed.map((t) => t.key)]), true)}>
                Add {listed.length} matching
              </button>
              <button className="link-btn" title="Draw only the ones that match the filter" onClick={() => onChange(new Set(listed.map((t) => t.key)), true)}>
                Only matching
              </button>
            </>
          ) : (
            <>
              <button className="link-btn" onClick={() => onChange(null, true)}>
                All
              </button>
              <button className="link-btn" onClick={() => onChange(new Set(), false)}>
                None
              </button>
            </>
          )}
          <button
            className="link-btn"
            title="Also draw every table linked by a foreign key to the ones drawn now"
            disabled={!shown || shown.size === 0}
            onClick={() => onChange(withRelated(tables, current()), true)}
          >
            + Related
          </button>
        </div>
        {selectedTable && (
          <button
            className="link-btn"
            title={`Draw only ${selectedTable.name} and the tables linked to it`}
            onClick={() => onChange(withRelated(tables, [selectedTable.key]), true)}
          >
            Only around {selectedTable.name}
          </button>
        )}
      </div>
      <div className="dg-picker-list" role="list">
        {listed.map((t) => (
          <label key={t.key} className="dg-picker-row" role="listitem" title={t.name}>
            <input type="checkbox" checked={isShown(t.key)} onChange={() => toggle(t.key)} />
            <span className="dg-picker-name">{t.name}</span>
            {t.kind === "view" && <span className="muted small">view</span>}
            {counts.get(t.key) ? (
              <span className="muted small" title={`Linked to ${counts.get(t.key)} other ${noun} by foreign keys`}>
                {counts.get(t.key)} ↔
              </span>
            ) : null}
          </label>
        ))}
        {!listed.length && <p className="muted small dg-insp-note">No {noun} match.</p>}
      </div>
    </aside>
  );
}
