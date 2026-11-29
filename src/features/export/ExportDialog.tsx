import { listen } from "@tauri-apps/api/event";
import { ask, open as openFile, save as saveFile } from "@tauri-apps/plugin-dialog";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import type { SessionInfo } from "../../lib/connections";
import { compactCount, metaApi, type DbObject } from "../../lib/meta";
import { Dialog } from "../../shell/Dialog";
import type { FeatureRequest } from "../host";
import {
  CANCELLED,
  MONGO_FORMATS,
  SQL_FORMATS,
  exportApi,
  newJobId,
  type ExportFormat,
  type ExportOptions,
  type ExportProgress,
  type ExportSummary,
} from "./exportApi";
import "./export.css";

type Phase =
  | { kind: "setup" }
  | { kind: "running"; jobId: string; progress: ExportProgress | null; cancelling: boolean }
  | { kind: "done"; summary: ExportSummary }
  | { kind: "cancelled" }
  | { kind: "failed"; message: string };

const DELIMITERS: { value: string; label: string }[] = [
  { value: ",", label: "Comma ( , )" },
  { value: ";", label: "Semicolon ( ; )" },
  { value: "\t", label: "Tab" },
  { value: "|", label: "Pipe ( | )" },
];

const plural = (n: number, word: string) => `${n.toLocaleString()} ${word}${n === 1 ? "" : "s"}`;

/**
 * Export tables, views or collections of one database to files: a SQL script, CSV, JSON, JSON
 * Lines, Markdown, Excel or INSERTs (MySQL, SQLite); Extended JSON, JSON Lines, CSV or a mongosh
 * script (MongoDB). The rows are streamed to disk in Rust; this dialog only shows progress.
 */
export function ExportDialog({
  info,
  request,
  onClose,
}: {
  info: SessionInfo;
  request: Extract<FeatureRequest, { kind: "export" }>;
  onClose: () => void;
}) {
  const engine = info.server.engine ?? info.connection.engine;
  const mongo = engine === "mongodb";
  const mysql = engine === "mysql" || engine === "mariadb";
  const formats = mongo ? MONGO_FORMATS : SQL_FORMATS;
  const noun = mongo ? "collection" : "table";

  const [objects, setObjects] = useState<DbObject[] | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [selected, setSelected] = useState<Set<string>>(new Set(request.tables ?? []));
  const [filter, setFilter] = useState("");
  const single = (request.tables?.length ?? 0) === 1;
  const [format, setFormat] = useState<ExportFormat>(
    mongo ? (single ? "mongo-json" : "mongo-json-lines") : single ? "csv" : "sql-script",
  );
  const [content, setContent] = useState<"both" | "structure" | "data">("both");
  const [dropExisting, setDropExisting] = useState(true);
  const [routines, setRoutines] = useState(!request.tables);
  const [batchSize, setBatchSize] = useState(mongo ? 500 : 200);
  const [header, setHeader] = useState(true);
  const [delimiter, setDelimiter] = useState(",");
  const [canonical, setCanonical] = useState(false);
  const [path, setPath] = useState("");
  const [phase, setPhase] = useState<Phase>({ kind: "setup" });
  const jobRef = useRef<string | null>(null);

  // The database's tables and views (or collections). A whole-database export starts with
  // every table ticked; views only when asked for.
  useEffect(() => {
    let live = true;
    metaApi
      .objects(info.sessionId, request.database)
      .then((list) => {
        if (!live) return;
        const rows = list.filter((o) => o.kind === "table" || o.kind === "view");
        setObjects(rows);
        if (!request.tables) setSelected(new Set(rows.filter((o) => o.kind === "table").map((o) => o.name)));
      })
      .catch((e) => live && setLoadError(String(e)));
    return () => {
      live = false;
    };
  }, [info.sessionId, request.database, request.tables]);

  // Progress events of this dialog's export only (other windows may be exporting too).
  useEffect(() => {
    const un = listen<ExportProgress>("export:progress", (e) => {
      if (e.payload.jobId !== jobRef.current) return;
      setPhase((p) => (p.kind === "running" ? { ...p, progress: e.payload } : p));
    });
    return () => {
      void un.then((f) => f());
      // Closed some other way while running (another feature dialog opened): stop the export.
      if (jobRef.current) void exportApi.cancel(jobRef.current);
    };
  }, []);

  const fmt = formats.find((f) => f.id === format) ?? formats[0];
  // In list order, so files and sheets follow the sidebar.
  const tables = useMemo(() => (objects ?? []).filter((o) => selected.has(o.name)).map((o) => o.name), [objects, selected]);
  const oneFile = fmt.oneFile || tables.length === 1;
  const ext = (format === "csv" || format === "mongo-csv") && delimiter === "\t" ? "tsv" : fmt.ext;
  // A file of another kind, or a folder instead of a file: choose again.
  const destKey = oneFile ? `file:${ext}` : "folder";
  const lastKey = useRef(destKey);
  useEffect(() => {
    if (lastKey.current !== destKey) {
      lastKey.current = destKey;
      setPath("");
    }
  }, [destKey]);

  const visible = useMemo(() => {
    const q = filter.trim().toLowerCase();
    return (objects ?? []).filter((o) => !q || o.name.toLowerCase().includes(q));
  }, [objects, filter]);

  const running = phase.kind === "running";

  function toggle(name: string) {
    setSelected((s) => {
      const next = new Set(s);
      if (next.has(name)) next.delete(name);
      else next.add(name);
      return next;
    });
  }

  function selectVisible(on: boolean) {
    setSelected((s) => {
      const next = new Set(s);
      for (const o of visible) {
        if (on) next.add(o.name);
        else next.delete(o.name);
      }
      return next;
    });
  }

  async function choose() {
    if (oneFile) {
      const base = fmt.oneFile ? request.database : tables[0];
      const picked = await saveFile({
        title: "Export to file",
        defaultPath: `${base}.${ext}`,
        filters: [{ name: fmt.label, extensions: [ext] }],
      });
      if (picked) setPath(picked);
    } else {
      const picked = await openFile({ title: `Export to folder (one file per ${noun})`, directory: true, multiple: false });
      if (typeof picked === "string") setPath(picked);
    }
  }

  function options(): ExportOptions {
    return {
      format,
      tables,
      path,
      structure: content !== "data",
      data: content !== "structure",
      dropExisting,
      routines: mysql && routines,
      batchSize: Math.max(1, Math.floor(batchSize) || 1),
      header,
      delimiter,
      canonical,
    };
  }

  async function start() {
    const opts = options();
    if (!oneFile) {
      // The folder may already hold files of the same names.
      const existing = (await exportApi.targets(opts)).filter((t) => t.exists);
      if (existing.length > 0) {
        const names = existing.map((t) => t.path.split(/[\\/]/).pop()).slice(0, 8);
        const more = existing.length > names.length ? `\n…and ${existing.length - names.length} more` : "";
        const ok = await ask(`${plural(existing.length, "file")} in this folder will be replaced:\n${names.join("\n")}${more}`, {
          title: "Replace files?",
          kind: "warning",
          okLabel: "Replace",
        });
        if (!ok) return;
      }
    }
    const jobId = newJobId();
    jobRef.current = jobId;
    setPhase({ kind: "running", jobId, progress: null, cancelling: false });
    try {
      const summary = await exportApi.run(info.sessionId, jobId, request.database, opts);
      setPhase({ kind: "done", summary });
    } catch (e) {
      const message = String(e);
      setPhase(message === CANCELLED ? { kind: "cancelled" } : { kind: "failed", message });
    } finally {
      jobRef.current = null;
    }
  }

  function cancel() {
    if (phase.kind !== "running") return;
    setPhase({ ...phase, cancelling: true });
    void exportApi.cancel(phase.jobId);
  }

  const canStart = tables.length > 0 && path !== "";

  const footer = (
    <>
      {phase.kind === "done" && (
        <button className="btn" onClick={() => void exportApi.reveal(phase.summary.path)}>
          {phase.summary.folder ? "Open Folder" : "Show in Folder"}
        </button>
      )}
      <span className="spacer" />
      {running ? (
        <button className="btn" disabled={phase.cancelling} onClick={cancel}>
          {phase.cancelling ? "Cancelling…" : "Cancel"}
        </button>
      ) : phase.kind === "setup" || phase.kind === "failed" || phase.kind === "cancelled" ? (
        <>
          <button className="btn" onClick={onClose}>
            Close
          </button>
          <button className="btn primary" disabled={!canStart} onClick={() => void start()}>
            Export
          </button>
        </>
      ) : (
        <button className="btn primary" onClick={onClose}>
          Done
        </button>
      )}
    </>
  );

  return (
    // While it runs, Esc and clicks outside don't close it: Cancel stops the export first.
    <Dialog title={`Export ${request.database}`} onClose={running ? () => {} : onClose} width={620} footer={footer}>
      {phase.kind === "running" ? (
        <Running phase={phase} total={tables.length} noun={noun} />
      ) : phase.kind === "done" ? (
        <Done summary={phase.summary} noun={noun} mongo={mongo} />
      ) : (
        <div className="export-setup">
          {phase.kind === "failed" && <div className="notice error">{phase.message}</div>}
          {phase.kind === "cancelled" && <div className="notice">Export cancelled. No files were written.</div>}

          <Section
            title={`${noun}s`}
            aside={
              <span className="inline small">
                <span className="muted">
                  {tables.length} of {objects?.length ?? 0}
                </span>
                <button className="link-btn" onClick={() => selectVisible(true)}>
                  All
                </button>
                <button className="link-btn" onClick={() => selectVisible(false)}>
                  None
                </button>
              </span>
            }
          >
            <input
              className="input"
              placeholder={`Filter ${noun}s`}
              value={filter}
              onChange={(e) => setFilter(e.target.value)}
              spellCheck={false}
            />
            <div className="export-tables" role="group" aria-label={`${noun}s to export`}>
              {loadError && <div className="export-empty">{loadError}</div>}
              {!loadError && objects === null && <div className="export-empty">Loading…</div>}
              {objects !== null && visible.length === 0 && <div className="export-empty">No {noun}s match.</div>}
              {visible.map((o) => (
                <label key={o.name} className="export-table">
                  <input type="checkbox" checked={selected.has(o.name)} onChange={() => toggle(o.name)} />
                  <span className="export-table-name">{o.name}</span>
                  {o.kind === "view" && <span className="export-kind">view</span>}
                  {o.rows != null && o.kind === "table" && (
                    <span className="export-rows" title="Estimated rows">
                      ~{compactCount(o.rows)}
                    </span>
                  )}
                </label>
              ))}
            </div>
          </Section>

          <Section title="Format">
            <Row label="Format">
              <select className="input" value={format} onChange={(e) => setFormat(e.target.value as ExportFormat)}>
                {formats.map((f) => (
                  <option key={f.id} value={f.id}>
                    {f.label}
                  </option>
                ))}
              </select>
            </Row>
            <Row label="">
              <span className="muted small">{fmt.hint}</span>
            </Row>

            {format === "sql-script" && (
              <>
                <Row label="Include">
                  <div className="segmented" role="radiogroup" aria-label="Include">
                    {(
                      [
                        ["both", "Structure and data"],
                        ["structure", "Structure only"],
                        ["data", "Data only"],
                      ] as const
                    ).map(([id, label]) => (
                      <button
                        key={id}
                        role="radio"
                        aria-checked={content === id}
                        className={content === id ? "seg active" : "seg"}
                        onClick={() => setContent(id)}
                      >
                        {label}
                      </button>
                    ))}
                  </div>
                </Row>
                {content !== "data" && (
                  <Row label="">
                    <label className="check">
                      <input type="checkbox" checked={dropExisting} onChange={(e) => setDropExisting(e.target.checked)} />
                      DROP … IF EXISTS before each CREATE
                    </label>
                  </Row>
                )}
                {content !== "data" && mysql && (
                  <Row label="">
                    <label className="check">
                      <input type="checkbox" checked={routines} onChange={(e) => setRoutines(e.target.checked)} />
                      Functions, procedures and triggers
                    </label>
                  </Row>
                )}
              </>
            )}

            {(format === "sql-script" && content !== "structure") || format === "insert" || format === "mongo-shell" ? (
              <Row label={format === "mongo-shell" ? "Per insertMany" : "Rows per INSERT"}>
                <input
                  className="input number-input"
                  type="number"
                  min={1}
                  max={100000}
                  value={batchSize}
                  onChange={(e) => setBatchSize(Number(e.target.value))}
                />
              </Row>
            ) : null}

            {(format === "csv" || format === "mongo-csv") && (
              <>
                <Row label="Delimiter">
                  <select className="input export-narrow" value={delimiter} onChange={(e) => setDelimiter(e.target.value)}>
                    {DELIMITERS.map((d) => (
                      <option key={d.label} value={d.value}>
                        {d.label}
                      </option>
                    ))}
                  </select>
                </Row>
                <Row label="">
                  <label className="check">
                    <input type="checkbox" checked={header} onChange={(e) => setHeader(e.target.checked)} />
                    Header row with the {mongo ? "field" : "column"} names
                  </label>
                </Row>
                {mongo && (
                  <Row label="">
                    <span className="muted small">
                      Columns come from the first 1,000 documents of each collection; arrays are written as JSON.
                    </span>
                  </Row>
                )}
              </>
            )}

            {(format === "mongo-json" || format === "mongo-json-lines") && (
              <Row label="">
                <label className="check">
                  <input type="checkbox" checked={canonical} onChange={(e) => setCanonical(e.target.checked)} />
                  Canonical Extended JSON (spells out every type, e.g. NumberLong)
                </label>
              </Row>
            )}

            {format === "xlsx" && (
              <Row label="">
                <span className="muted small">
                  A sheet holds up to 1,048,575 rows, and the workbook is built in memory before it is saved. For very large
                  tables, use CSV.
                </span>
              </Row>
            )}
          </Section>

          <Section title="Destination">
            <Row label={oneFile ? "File" : "Folder"}>
              <div className="inline">
                <input
                  className="input mono"
                  readOnly
                  value={path}
                  placeholder={oneFile ? `Choose a .${ext} file` : `Choose a folder: one file per ${noun}`}
                  title={path}
                />
                <button className="btn" onClick={() => void choose()}>
                  Choose…
                </button>
              </div>
            </Row>
          </Section>
        </div>
      )}
    </Dialog>
  );
}

function Running({ phase, total, noun }: { phase: Extract<Phase, { kind: "running" }>; total: number; noun: string }) {
  const p = phase.progress;
  const count = p?.count || total;
  const finished = p ? p.index + (p.done ? 1 : 0) : 0;
  const pct = count > 0 ? Math.min(100, (finished / count) * 100) : 0;
  return (
    <div className="export-running" aria-live="polite">
      <div className="export-bar" role="progressbar" aria-valuemin={0} aria-valuemax={count} aria-valuenow={finished}>
        <div className="export-bar-fill" style={{ width: `${pct}%` }} />
      </div>
      {p ? (
        <div className="export-status">
          <span className="export-status-table">{p.table}</span>
          <span className="muted">
            {noun} {Math.min(p.index + 1, count)} of {count} · {plural(p.rows, noun === "collection" ? "document" : "row")}
            {p.done ? " · done" : ""}
          </span>
        </div>
      ) : (
        <div className="muted">Starting…</div>
      )}
      {phase.cancelling && <div className="muted small">Stopping, and removing the files written so far…</div>}
    </div>
  );
}

function Done({ summary, noun, mongo }: { summary: ExportSummary; noun: string; mongo: boolean }) {
  const unit = mongo ? "document" : "row";
  return (
    <div className="export-done">
      <div className="notice ok">
        <span>
          Exported {plural(summary.rows, unit)} from {plural(summary.tables, noun)}
          {summary.folder ? ` into ${plural(summary.files.length, "file")}` : ""}.
        </span>
      </div>
      <div className="export-path mono" title={summary.path}>
        {summary.path}
      </div>
      {summary.notes.length > 0 && (
        <ul className="export-notes">
          {summary.notes.map((n) => (
            <li key={n}>{n}</li>
          ))}
        </ul>
      )}
      {summary.files.length > 1 && (
        <div className="export-files">
          {summary.files.map((f, i) => (
            <div key={`${f.table}-${i}`} className="export-file">
              <span className="export-table-name">{summary.folder ? f.path.split(/[\\/]/).pop() : f.table}</span>
              <span className="muted">{plural(f.rows, unit)}</span>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

function Section({ title, aside, children }: { title: string; aside?: ReactNode; children: ReactNode }) {
  return (
    <section className="form-section">
      <div className="form-section-head">
        <span>{title}</span>
        {aside}
      </div>
      {children}
    </section>
  );
}

function Row({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="form-row">
      <span className="form-label">{label}</span>
      <div className="form-field">{children}</div>
    </div>
  );
}
