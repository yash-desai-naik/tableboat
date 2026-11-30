import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { ask, save as saveFile } from "@tauri-apps/plugin-dialog";
import { errorText, type SessionInfo } from "../../lib/connections";
import { openObject, type DiagramTab } from "../../lib/workspace";
import { onRefresh, refreshAll } from "../../lib/refresh";
import { fmtShortcut } from "../../lib/platform";
import { openQuery } from "../../editor/actions";
import { Dialog } from "../../shell/Dialog";
import { DownloadIcon, PlusIcon, RefreshIcon, SearchIcon, TrashIcon } from "../../shell/Icons";
import { Menu, type MenuItem } from "../../shell/Menu";
import { dialectFor, FK_ACTIONS, schemaApi, type ApplyResult, type ForeignKey, type Plan, type SchemaModel } from "./api";
import { Canvas, type CanvasApi, type Status } from "./Canvas";
import { diagramSvg, svgToPngBase64 } from "./exportImage";
import { Inspector } from "./Inspector";
import { autoLayout, freeSpot, type Point } from "./layout";
import { TablePicker } from "./TablePicker";
import {
  addTable,
  commit,
  deleteTable,
  fromLoaded,
  getState,
  loadPositions,
  loadShown,
  newForeignKeyName,
  redo,
  savePositions,
  saveShown,
  setForeignKeys,
  subscribe,
  toModel,
  undo,
  update,
  withRelated,
  type DTable,
} from "./store";

/** More tables than this and the diagram starts with the table picker instead of drawing them all. */
const BIG_DATABASE = 40;
import "./diagram.css";

function useDiagram(tabId: string) {
  useSyncExternalStore(
    useCallback((l) => subscribe(tabId, l), [tabId]),
    () => getState(tabId).version,
  );
  return getState(tabId);
}

/** Tables with a position: saved ones by name, the rest laid out next to them. */
function placeTables(tables: DTable[], current: Map<string, Point>, saved: Map<string, Point>): Map<string, Point> {
  const out = new Map<string, Point>();
  const missing: DTable[] = [];
  for (const t of tables) {
    const p = current.get(t.key) ?? saved.get(t.name);
    if (p) out.set(t.key, p);
    else missing.push(t);
  }
  if (missing.length) {
    const laid = autoLayout(missing.map((t) => ({ key: t.key, table: t })));
    let dx = 0;
    if (out.size) {
      let maxX = -Infinity;
      let minX = Infinity;
      for (const p of out.values()) maxX = Math.max(maxX, p.x + 360);
      for (const p of laid.values()) minX = Math.min(minX, p.x);
      dx = maxX + 80 - minX;
    }
    for (const [k, p] of laid) out.set(k, { x: p.x + dx, y: p.y });
  }
  return out;
}

/** Saved positions, overridden by where the tables are on screen now (by name: keys change after Apply). */
function withCurrent(saved: Map<string, Point>, tables: DTable[], positions: Map<string, Point>) {
  const out = new Map(saved);
  for (const t of tables) {
    const p = positions.get(t.key);
    if (p) out.set(t.name, p);
  }
  return out;
}

/**
 * Which tables a diagram starts with: the saved choice; otherwise all of them, or, for a big
 * database, none yet with the table picker open.
 */
function firstShown(tables: DTable[], saved: string[] | null | undefined): { shown: Set<string> | null; picker: boolean; shownReady: true } {
  if (saved) {
    const names = new Set(saved.map((n) => n.toLowerCase()));
    const shown = new Set(tables.filter((t) => names.has(t.name.toLowerCase())).map((t) => t.key));
    return { shown, picker: shown.size === 0, shownReady: true };
  }
  if (saved === undefined && tables.length > BIG_DATABASE) return { shown: new Set(), picker: true, shownReady: true };
  return { shown: null, picker: false, shownReady: true };
}

const loading = new Set<string>();

/**
 * Load (or reload) the schema. The designer keeps unapplied edits on a reload; otherwise the
 * design starts again from what's in the database.
 */
async function load(tabId: string, info: SessionInfo, database: string, design: boolean) {
  if (loading.has(tabId)) return;
  loading.add(tabId);
  const s = getState(tabId);
  if (!s.loaded) update(tabId, { status: "loading", error: null });
  try {
    const [model, saved, savedShown] = await Promise.all([
      schemaApi.load(info.sessionId, database),
      loadPositions(info.connection.id, database),
      loadShown(info.connection.id, database),
    ]);
    let now = getState(tabId);
    let keep = design && now.past.length > 0;
    if (keep && now.loaded && JSON.stringify(now.loaded) !== JSON.stringify(model)) {
      // The database changed under unapplied edits (e.g. SQL run in another tab). The design's
      // loaded names may no longer match, and planning it against the new structure could turn
      // a rename into drop + create: never mix the two.
      const restart = await ask(
        `The structure of ${database} changed since the designer read it. Start the design again from the database? Your unapplied edits will be lost.\n\nChoose No to keep your edits to look at or copy: Apply is refused until the design starts again from the database.`,
        { title: "Structure changed", kind: "warning" },
      );
      if (!restart) {
        update(tabId, { status: "ready" });
        return;
      }
      now = getState(tabId);
      keep = false;
    }
    const base = fromLoaded(model, design);
    const tables = keep ? now.tables : base;
    update(tabId, {
      status: "ready",
      error: null,
      loaded: model,
      base: keep ? now.base : base,
      tables,
      past: keep ? now.past : [],
      future: keep ? now.future : [],
      positions: placeTables(tables, now.positions, withCurrent(saved, now.tables, now.positions)),
      selected: now.selected && tables.some((t) => t.key === now.selected) ? now.selected : null,
      ...(now.shownReady ? {} : firstShown(tables, savedShown)),
    });
  } catch (err) {
    update(tabId, { status: "error", error: errorText(err) });
  } finally {
    loading.delete(tabId);
  }
}

/** A plan together with the structure and design it was made from (Apply re-checks both). */
interface PlanFor extends Plan {
  before: SchemaModel;
  after: SchemaModel;
}

function sameTable(a: DTable, b: DTable) {
  return JSON.stringify(a) === JSON.stringify(b);
}

/** The ER diagram (mode "er") and the schema designer (mode "design") on one canvas. */
export function DiagramView({ info, tab }: { info: SessionInfo; tab: DiagramTab }) {
  const tabId = tab.id;
  const engine = info.server.engine ?? info.connection.engine;
  const dialect = dialectFor(engine);
  const sqlDialect = dialect === "sqlite" ? "sqlite" : "mysql";
  const design = tab.mode === "design" && dialect !== "mongodb";
  const s = useDiagram(tabId);
  const canvas = useRef<CanvasApi | null>(null);
  const [query, setQuery] = useState("");
  const [matchIndex, setMatchIndex] = useState(0);
  const [plan, setPlan] = useState<PlanFor | null>(null);
  const [planError, setPlanError] = useState<string | null>(null);
  const [showChanges, setShowChanges] = useState(true);
  const [linkDraft, setLinkDraft] = useState<{ from: { key: string; column: string }; to: { key: string; column: string } } | null>(null);
  // The plan the Apply dialog was opened with. Kept apart from `plan`, which is cleared and
  // rebuilt after Apply, so the dialog stays open to show the result.
  const [applying, setApplying] = useState<PlanFor | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [menu, setMenu] = useState<{ x: number; y: number; items: MenuItem[] } | null>(null);
  const planSeq = useRef(0);

  useEffect(() => {
    if (s.status === "loading" && !s.loaded) void load(tabId, info, tab.database, design);
    // Refresh (Ctrl+R, or after Apply): reload, keeping unapplied design edits.
    return onRefresh(() => void load(tabId, info, tab.database, design));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tabId]);

  // Live SQL for the design, a moment after the last edit; late answers are dropped.
  useEffect(() => {
    if (!design || !s.loaded) return;
    const seq = ++planSeq.current;
    const before = s.loaded;
    const after = toModel(s.tables);
    const timer = window.setTimeout(() => {
      schemaApi
        .plan(info.sessionId, tab.database, before, after)
        .then((p) => {
          if (seq === planSeq.current) {
            setPlan({ ...p, before, after });
            setPlanError(null);
          }
        })
        .catch((err) => {
          if (seq === planSeq.current) setPlanError(errorText(err));
        });
    }, 180);
    return () => window.clearTimeout(timer);
  }, [design, s.loaded, s.tables, info.sessionId, tab.database]);

  // Undo / redo / delete in the designer (text fields keep their own undo).
  useEffect(() => {
    if (!design) return;
    const onKey = (e: KeyboardEvent) => {
      const el = e.target as HTMLElement | null;
      if (el?.closest?.("input, textarea, select, .cm-editor, .dialog, .menu")) return;
      if (document.querySelector(".overlay")) return;
      const mod = e.ctrlKey || e.metaKey;
      const key = e.key.toLowerCase();
      if (mod && !e.altKey && key === "z" && !e.shiftKey) {
        e.preventDefault();
        undo(tabId);
      } else if (mod && !e.altKey && (key === "y" || (key === "z" && e.shiftKey))) {
        e.preventDefault();
        redo(tabId);
      } else if (e.key === "Delete" && !mod) {
        const st = getState(tabId);
        const t = st.tables.find((x) => x.key === st.selected);
        if (t && t.kind === "table" && !t.locked) {
          e.preventDefault();
          commit(tabId, deleteTable(st.tables, t.key));
          update(tabId, { selected: null });
        }
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [design, tabId]);

  const matches = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return [] as DTable[];
    return s.tables.filter((t) => t.name.toLowerCase().includes(q));
  }, [query, s.tables]);
  const matchKeys = useMemo(() => new Set(matches.map((t) => t.key)), [matches]);

  const status = useMemo(() => {
    const m = new Map<string, Status>();
    if (!design) return m;
    const base = new Map(s.base.map((t) => [t.key, t]));
    for (const t of s.tables) {
      const b = base.get(t.key);
      if (!b) m.set(t.key, "added");
      else if (b !== t && !sameTable(b, t)) m.set(t.key, "changed");
    }
    return m;
  }, [design, s.base, s.tables]);

  // What's drawn: the chosen tables, plus tables added in the designer.
  const visible = useMemo(
    () => (s.shown ? s.tables.filter((t) => s.shown!.has(t.key) || status.get(t.key) === "added") : s.tables),
    [s.tables, s.shown, status],
  );

  /**
   * Choose the tables to draw. `arrange` lays the chosen tables out again (for bulk changes);
   * otherwise tables that weren't drawn before are put in a free spot next to a related one.
   */
  const setShown = (next: Set<string> | null, arrange: boolean) => {
    const st = getState(tabId);
    const all = next === null || next.size >= st.tables.length;
    const shown = all ? null : next;
    const drawn = shown ? st.tables.filter((t) => shown.has(t.key)) : st.tables;
    let positions = st.positions;
    if (arrange && drawn.length) {
      positions = new Map(st.positions);
      for (const [k, p] of autoLayout(drawn.map((t) => ({ key: t.key, table: t })))) positions.set(k, p);
    } else if (shown) {
      const before = st.shown ?? new Set(st.tables.map((t) => t.key));
      const added = drawn.filter((t) => !before.has(t.key));
      if (added.length) {
        positions = new Map(st.positions);
        const taken = drawn.filter((t) => before.has(t.key)).map((t) => positions.get(t.key)).filter((p): p is Point => !!p);
        for (const t of added) {
          const near = [...withRelated(st.tables, [t.key])].map((k) => (k !== t.key && before.has(k) ? positions.get(k) : undefined)).find(Boolean);
          const p = freeSpot(taken, near);
          positions.set(t.key, p);
          taken.push(p);
        }
      }
    }
    update(tabId, { shown, positions });
    saveShown(info.connection.id, tab.database, shown ? drawn.map((t) => t.name) : null);
    if (positions !== st.positions) savePos(positions);
    if (arrange) window.setTimeout(() => canvas.current?.fit(), 0);
    else if (shown && st.shown) {
      // One table ticked: bring it into view.
      const added = drawn.filter((t) => !st.shown!.has(t.key));
      if (added.length === 1) window.setTimeout(() => canvas.current?.centerOn(added[0].key), 0);
    }
  };

  // "Show in Diagram" on a table: that table and the tables it's linked to.
  useEffect(() => {
    if (s.status !== "ready" || !tab.focus?.length) return;
    const names = new Set(tab.focus.map((n) => n.toLowerCase()));
    const keys = s.tables.filter((t) => names.has(t.name.toLowerCase())).map((t) => t.key);
    if (!keys.length) return;
    setShown(withRelated(s.tables, keys), true);
    update(tabId, { selected: keys[0] });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tab.focusSeq, s.status === "ready"]);

  const savePos = (positions: Map<string, Point>) => {
    const byName = new Map<string, Point>();
    for (const t of getState(tabId).tables) {
      const p = positions.get(t.key);
      if (p) byName.set(t.name, p);
    }
    savePositions(info.connection.id, tab.database, byName);
  };

  const onMove = (key: string, p: Point) => {
    const positions = new Map(getState(tabId).positions);
    positions.set(key, p);
    update(tabId, { positions });
    savePos(positions);
  };

  const goToMatch = (step: number) => {
    if (!matches.length) return;
    const i = (((matchIndex + step) % matches.length) + matches.length) % matches.length;
    setMatchIndex(i);
    const shown = getState(tabId).shown;
    if (shown && !shown.has(matches[i].key)) setShown(new Set([...shown, matches[i].key]), false);
    const key = matches[i].key;
    window.setTimeout(() => canvas.current?.centerOn(key), 0);
    update(tabId, { selected: matches[i].key });
  };

  const relayout = () => {
    const positions = new Map(s.positions);
    for (const [k, p] of autoLayout(visible.map((t) => ({ key: t.key, table: t })))) positions.set(k, p);
    update(tabId, { positions });
    savePos(positions);
    window.setTimeout(() => canvas.current?.fit(), 0);
  };

  async function exportImage(kind: "svg" | "png") {
    const el = document.querySelector(".dg-canvas") as HTMLElement | null;
    if (!el || !visible.length) return;
    const path = await saveFile({
      title: kind === "svg" ? "Export diagram as SVG" : "Export diagram as PNG",
      defaultPath: `${tab.database}-diagram.${kind}`,
      filters: [{ name: kind.toUpperCase(), extensions: [kind] }],
    });
    if (!path) return;
    try {
      const { svg, width, height } = diagramSvg(visible, s.positions, el);
      if (kind === "svg") await schemaApi.saveText(path, svg);
      else await schemaApi.saveBase64(path, await svgToPngBase64(svg, width, height));
      setNotice(`Saved ${path}`);
    } catch (err) {
      setNotice(`Could not export: ${errorText(err)}`);
    }
  }

  function exportMenu(x: number, y: number) {
    setMenu({
      x,
      y,
      items: [
        { label: "Export as SVG…", onSelect: () => void exportImage("svg") },
        { label: "Export as PNG…", onSelect: () => void exportImage("png") },
      ],
    });
  }

  const addNewTable = () => {
    const at = canvas.current?.center() ?? { x: 0, y: 0 };
    const { tables, key } = addTable(getState(tabId).tables, sqlDialect);
    commit(tabId, tables);
    const positions = new Map(getState(tabId).positions);
    positions.set(key, at);
    update(tabId, { positions, selected: key });
  };

  const statements = plan?.statements ?? [];
  const script = statements.length ? `${statements.join(";\n\n")};\n` : "";
  const selectedTable = design ? s.tables.find((t) => t.key === s.selected) : undefined;

  if (s.status === "error") {
    return (
      <div className="dg-view">
        <div className="results-note">
          Could not read the structure of {tab.database}: {s.error}
          <div style={{ marginTop: 10 }}>
            <button className="btn" onClick={() => void load(tabId, info, tab.database, design)}>
              Try again
            </button>
          </div>
        </div>
      </div>
    );
  }
  if (s.status === "loading" && !s.loaded) {
    return (
      <div className="dg-view">
        <div className="results-note">Reading the structure of {tab.database}…</div>
      </div>
    );
  }

  const tableCount = s.tables.filter((t) => t.kind === "table").length;
  const viewCount = s.tables.length - tableCount;
  const relCount = s.tables.reduce((n, t) => n + t.foreignKeys.length, 0);

  return (
    <div className="dg-view">
      <div className="results-bar toolbar">
        <label className="search-box" title="Find a table (Enter: next match)">
          <SearchIcon size={14} />
          <input
            className="search-input"
            placeholder="Find table"
            value={query}
            spellCheck={false}
            onChange={(e) => {
              setQuery(e.target.value);
              setMatchIndex(-1);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                goToMatch(e.shiftKey ? -1 : 1);
              } else if (e.key === "Escape") {
                setQuery("");
              }
            }}
          />
          {query && <span className="dg-match-count">{matches.length ? `${Math.max(0, matchIndex) + 1}/${matches.length}` : "0"}</span>}
        </label>
        <button
          className={`btn small-btn${s.picker ? " active" : ""}`}
          title="Choose the tables to draw"
          onClick={() => update(tabId, { picker: !s.picker })}
        >
          {s.shown ? `${visible.length} of ${s.tables.length}` : `All ${s.tables.length}`} {dialect === "mongodb" ? "collections" : "tables"}
        </button>
        {design && (
          <div className="tool-group">
            <button className="icon-btn" title="Add a table" onClick={addNewTable}>
              <PlusIcon />
            </button>
            <button
              className="icon-btn danger"
              title="Delete the selected table (Delete)"
              disabled={!selectedTable || selectedTable.kind !== "table" || !!selectedTable.locked}
              onClick={() => {
                if (!selectedTable) return;
                commit(tabId, deleteTable(s.tables, selectedTable.key));
                update(tabId, { selected: null });
              }}
            >
              <TrashIcon />
            </button>
            <button className="icon-btn" title={`Undo (${fmtShortcut("Ctrl+Z")})`} disabled={!s.past.length} onClick={() => undo(tabId)}>
              <UndoIcon />
            </button>
            <button className="icon-btn" title={`Redo (${fmtShortcut("Ctrl+Y")})`} disabled={!s.future.length} onClick={() => redo(tabId)}>
              <UndoIcon redo />
            </button>
          </div>
        )}
        <span className="results-summary">
          {tableCount} {dialect === "mongodb" ? "collections" : "tables"}
          {viewCount ? `, ${viewCount} views` : ""}
          {dialect !== "mongodb" ? `, ${relCount} relations` : ""}
        </span>
        {notice && (
          <span className="results-status" title={notice} onClick={() => setNotice(null)}>
            {notice}
          </span>
        )}
        <span className="spacer" />
        {design && (
          <div className="tool-group pending">
            <button className="btn small-btn" disabled={!statements.length} onClick={() => openQuery(script)} title="Open the generated SQL in a new SQL tab">
              Open in SQL Editor
            </button>
            <button
              className="btn primary small-btn"
              disabled={!statements.length || !!plan?.errors.length}
              title={plan?.errors.length ? "Fix the problems listed under Changes first" : "Review and run the generated SQL"}
              onClick={() => plan && setApplying(plan)}
            >
              Apply{statements.length ? ` ${statements.length}` : ""}…
            </button>
          </div>
        )}
        <div className="tool-group">
          <button className="icon-btn" title="Arrange the tables automatically" onClick={relayout}>
            <LayoutIcon />
          </button>
          <button className="icon-btn" title="Export the diagram as SVG or PNG" onClick={(e) => exportMenu(e.clientX - 140, e.clientY + 12)}>
            <DownloadIcon />
          </button>
          <button className="icon-btn" title={`Reload from the database (${fmtShortcut("Ctrl+R")})`} onClick={() => void load(tabId, info, tab.database, design)}>
            <RefreshIcon />
          </button>
        </div>
      </div>

      {tab.mode === "design" && dialect === "mongodb" && (
        <div className="dg-banner">The schema designer isn't available for MongoDB: collections have no fixed columns. This is the read-only diagram.</div>
      )}
      {s.loaded?.notes.map((n) => (
        <div key={n} className="dg-banner muted">
          {n}
        </div>
      ))}

      <div className="dg-body">
        {s.picker && (
          <TablePicker
            tables={s.tables}
            shown={s.shown}
            selected={s.selected}
            noun={dialect === "mongodb" ? "collections" : "tables"}
            onChange={setShown}
            onClose={() => update(tabId, { picker: false })}
          />
        )}
        <div className="dg-main">
          {s.tables.length === 0 && !design ? (
            <div className="results-note">{tab.database} has no tables.</div>
          ) : visible.length === 0 && s.tables.length > 0 ? (
            <div className="dg-empty">
              <p>
                {tab.database} has {s.tables.length} {dialect === "mongodb" ? "collections" : "tables"}. Choose the ones to draw in the list on the left,
                or find one with the search box.
              </p>
              {!s.picker && (
                <button className="btn primary" onClick={() => update(tabId, { picker: true })}>
                  Choose tables
                </button>
              )}
            </div>
          ) : (
            <Canvas
              tables={visible}
              positions={s.positions}
              initialView={s.view}
              onViewChange={(v) => {
                // Kept for when the tab is shown again; not a change anyone listens to.
                getState(tabId).view = v;
              }}
              selected={s.selected}
              onSelect={(key) => update(tabId, { selected: key })}
              onMove={onMove}
              onOpen={(t) => {
                // In the designer only tables that exist in the database can be opened.
                if (design && t.original === null) return;
                openObject({ database: tab.database, kind: t.kind, name: t.name }, true);
              }}
              matches={matchKeys}
              design={design}
              status={status}
              onLink={
                design
                  ? (from, to) => {
                      const target = s.tables.find((t) => t.key === to.key);
                      const source = s.tables.find((t) => t.key === from.key);
                      if (target?.kind === "view") setNotice("A foreign key can't point at a view.");
                      else if (source?.locked) setNotice(`${source.name} can't be changed in the designer.`);
                      else setLinkDraft({ from, to });
                    }
                  : undefined
              }
              apiRef={canvas}
            />
          )}
          {design && s.tables.length === 0 && (
            <div className="dg-empty">
              <p>No tables yet.</p>
              <button className="btn primary" onClick={addNewTable}>
                Add a table
              </button>
            </div>
          )}
          {design && (
            <ChangesPanel
              open={showChanges}
              onToggle={() => setShowChanges(!showChanges)}
              plan={plan}
              planError={planError}
              script={script}
            />
          )}
        </div>
        {selectedTable && (
          <Inspector key={selectedTable.key} tabId={tabId} table={selectedTable} dialect={sqlDialect} onClose={() => update(tabId, { selected: null })} />
        )}
      </div>

      {linkDraft && (
        <ForeignKeyDialog
          tables={s.tables}
          draft={linkDraft}
          onClose={() => setLinkDraft(null)}
          onAdd={(fk) => {
            const st = getState(tabId);
            const t = st.tables.find((x) => x.key === linkDraft.from.key);
            if (t) commit(tabId, setForeignKeys(st.tables, t.key, [...t.foreignKeys, fk]));
            setLinkDraft(null);
            update(tabId, { selected: linkDraft.from.key });
          }}
        />
      )}
      {applying && (
        <ApplyDialog
          info={info}
          database={tab.database}
          plan={applying}
          onClose={() => setApplying(null)}
          onDone={(r) => {
            // Nothing changed when the first statement failed (or SQLite rolled back): keep the design.
            const changed = !r.failed || (!r.rolledBack && r.executed > 0);
            if (changed) {
              setPlan(null);
              savePos(getState(tabId).positions);
              update(tabId, { past: [], future: [], coalesce: null });
            }
            refreshAll();
          }}
        />
      )}
      {menu && <Menu x={menu.x} y={menu.y} items={menu.items} onClose={() => setMenu(null)} />}
    </div>
  );
}

function ChangesPanel({ open, onToggle, plan, planError, script }: { open: boolean; onToggle: () => void; plan: Plan | null; planError: string | null; script: string }) {
  const count = plan?.statements.length ?? 0;
  const problems = plan?.errors.length ?? 0;
  return (
    <div className={open ? "dg-changes open" : "dg-changes"}>
      <button className="dg-changes-head" onClick={onToggle} aria-expanded={open}>
        <span className="dg-changes-title">Changes</span>
        <span className="muted small">
          {planError ? "Could not build the SQL" : count === 0 ? "No changes" : `${count} statement${count === 1 ? "" : "s"}`}
          {problems ? ` · ${problems} problem${problems === 1 ? "" : "s"}` : ""}
        </span>
        <span className="spacer" />
        <span className="muted small">{open ? "Hide" : "Show"}</span>
      </button>
      {open && (
        <div className="dg-changes-body">
          {planError && <div className="notice error">{planError}</div>}
          {plan?.errors.map((e) => (
            <div key={e} className="notice error">
              {e}
            </div>
          ))}
          {plan?.warnings.map((w) => (
            <div key={w} className="dg-warning">
              {w}
            </div>
          ))}
          {script ? <pre className="dg-sql">{script}</pre> : <p className="muted small">Edit the tables to see the SQL that would make those changes.</p>}
        </div>
      )}
    </div>
  );
}

function ForeignKeyDialog({
  tables,
  draft,
  onClose,
  onAdd,
}: {
  tables: DTable[];
  draft: { from: { key: string; column: string }; to: { key: string; column: string } };
  onClose: () => void;
  onAdd: (fk: ForeignKey) => void;
}) {
  const from = tables.find((t) => t.key === draft.from.key);
  const to = tables.find((t) => t.key === draft.to.key);
  const [name, setName] = useState(() => (from ? newForeignKeyName(tables, from, draft.from.column) : "fk"));
  const [onDelete, setOnDelete] = useState("NO ACTION");
  const [onUpdate, setOnUpdate] = useState("NO ACTION");
  if (!from || !to) return null;
  const add = () =>
    onAdd({ name: name.trim() || "fk", columns: [draft.from.column], refTable: to.name, refColumns: [draft.to.column], onDelete, onUpdate });
  return (
    <Dialog
      title="Add Foreign Key"
      onClose={onClose}
      width={460}
      footer={
        <>
          <span className="spacer" />
          <button className="btn" onClick={onClose}>
            Cancel
          </button>
          <button className="btn primary" onClick={add}>
            Add
          </button>
        </>
      }
    >
      <p className="mono">
        {from.name}.{draft.from.column} → {to.name}.{draft.to.column}
      </p>
      <div className="form-row">
        <span className="form-label">Name</span>
        <input className="input mono" value={name} spellCheck={false} onChange={(e) => setName(e.target.value)} onKeyDown={(e) => e.key === "Enter" && add()} />
      </div>
      <div className="form-row">
        <span className="form-label">On delete</span>
        <select className="input" value={onDelete} onChange={(e) => setOnDelete(e.target.value)}>
          {FK_ACTIONS.map((a) => (
            <option key={a}>{a}</option>
          ))}
        </select>
      </div>
      <div className="form-row">
        <span className="form-label">On update</span>
        <select className="input" value={onUpdate} onChange={(e) => setOnUpdate(e.target.value)}>
          {FK_ACTIONS.map((a) => (
            <option key={a}>{a}</option>
          ))}
        </select>
      </div>
      <p className="muted small">The key's column and the referenced column need compatible types; the referenced column should be a key.</p>
    </Dialog>
  );
}

function ApplyDialog({
  info,
  database,
  plan,
  onClose,
  onDone,
}: {
  info: SessionInfo;
  database: string;
  plan: PlanFor;
  onClose: () => void;
  onDone: (r: ApplyResult) => void;
}) {
  // The plan is rebuilt after a reload: keep the statements that were confirmed, with the
  // structure and design they were planned from. The backend reads the structure again and
  // refuses to run them if it's no longer that.
  const [confirmed] = useState(plan);
  const { statements, warnings } = confirmed;
  const [running, setRunning] = useState(false);
  const [result, setResult] = useState<ApplyResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const sqlite = (info.server.engine ?? info.connection.engine) === "sqlite";
  const production = info.connection.tag === "production";

  const run = async () => {
    setRunning(true);
    setError(null);
    try {
      const r = await schemaApi.apply(info.sessionId, database, confirmed.before, confirmed.after, statements);
      setResult(r);
      onDone(r);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setRunning(false);
    }
  };

  const footer = result ? (
    <>
      <span className="spacer" />
      <button className="btn primary" onClick={onClose}>
        Close
      </button>
    </>
  ) : (
    <>
      <span className="spacer" />
      <button className="btn" onClick={onClose} disabled={running}>
        Cancel
      </button>
      <button className="btn primary" onClick={() => void run()} disabled={running}>
        {running ? "Running…" : `Run ${statements.length} statement${statements.length === 1 ? "" : "s"}`}
      </button>
    </>
  );

  return (
    <Dialog title={`Apply Changes to ${database}`} onClose={running ? () => {} : onClose} width={720} footer={footer}>
      {result ? (
        result.failed ? (
          <>
            <div className="notice error">
              Statement {result.failed.index + 1} of {statements.length} failed: {result.failed.error}
            </div>
            <pre className="dg-sql dg-sql-failed">{result.failed.statement}</pre>
            <p>
              {result.rolledBack
                ? "Everything was rolled back; the database is as it was. Your design is kept."
                : result.executed > 0
                  ? `The ${result.executed} statement${result.executed === 1 ? "" : "s"} before it stayed applied (MySQL DDL can't be rolled back). The designer now shows the database as it is.`
                  : "Nothing was changed. Your design is kept."}
            </p>
          </>
        ) : (
          <div className="notice ok">
            Done: {result.executed} statement{result.executed === 1 ? "" : "s"} ran. The diagram and the sidebar were reloaded.
          </div>
        )
      ) : (
        <>
          {production && <div className="notice error">This connection is tagged Production.</div>}
          <p>
            {sqlite
              ? "SQLite runs this in one transaction: if any statement fails, nothing is changed."
              : "MySQL can't roll back DDL: each statement is committed as it runs. If one fails, the ones before it stay applied and the rest don't run."}
          </p>
          {warnings.map((w) => (
            <div key={w} className="dg-warning">
              {w}
            </div>
          ))}
          <pre className="dg-sql dg-sql-confirm">{`${statements.join(";\n\n")};`}</pre>
          {error && <div className="notice error">{error}</div>}
        </>
      )}
    </Dialog>
  );
}

function UndoIcon({ redo = false }: { redo?: boolean }) {
  return (
    <svg width={16} height={16} viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth={1.5} strokeLinecap="round" strokeLinejoin="round" aria-hidden="true" style={redo ? { transform: "scaleX(-1)" } : undefined}>
      <path d="M5.5 3.5 2.5 6.5l3 3" />
      <path d="M2.5 6.5h7a4 4 0 0 1 0 8H7" />
    </svg>
  );
}

function LayoutIcon() {
  return (
    <svg width={16} height={16} viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth={1.5} strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <rect x="2" y="2.5" width="4.5" height="4" rx="1" />
      <rect x="9.5" y="2.5" width="4.5" height="4" rx="1" />
      <rect x="9.5" y="9.5" width="4.5" height="4" rx="1" />
      <path d="M6.5 4.5h3M11.75 6.5v3" />
    </svg>
  );
}
