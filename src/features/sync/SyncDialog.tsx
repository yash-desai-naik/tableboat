import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { Fragment, useEffect, useMemo, useRef, useState } from "react";
import { PasswordDialog } from "../../connections/ConnectionList";
import { api, displayName, errorText, tagInfo, type ConnectionSummary, type SessionInfo } from "../../lib/connections";
import { compactCount, metaApi, type DbObject } from "../../lib/meta";
import { Dialog } from "../../shell/Dialog";
import type { FeatureRequest } from "../host";
import { syncApi, syncFamily, type ApplyResult, type Plan, type Sample, type SyncEnd, type SyncProgress, type TablePlan } from "./syncApi";
import "./sync.css";

type Which = "source" | "dest";

interface SideState {
  connId: string;
  end: SyncEnd | null;
  database: string;
  loading: boolean;
  error: string | null;
}

const emptySide: SideState = { connId: "", end: null, database: "", loading: false, error: null };

type Phase =
  | { kind: "setup" }
  | { kind: "planning"; runId: string; progress: SyncProgress | null }
  | { kind: "applying"; runId: string; progress: SyncProgress | null; cancelling: boolean }
  | { kind: "done"; result: ApplyResult }
  | { kind: "failed"; message: string };

const plural = (n: number, word: string) => `${n.toLocaleString()} ${word}${n === 1 ? "" : "s"}`;

/** The database a connection opens in, if it's one of the server's. */
function defaultDatabase(end: SyncEnd, wanted?: string | null): string {
  const list = end.databases;
  for (const d of [wanted, end.server.database, end.connection.database]) {
    if (d && list.includes(d)) return d;
  }
  return list[0] ?? "";
}

/**
 * Sync tables from a source connection to a destination, one way: after a sync each destination
 * table equals the source table (rows only in the destination are deleted). Always a dry run
 * (Plan) first; Apply runs in one transaction. Remote destinations need Danger mode. The rules
 * are in docs/SYNC.md.
 */
export function SyncDialog({
  info,
  request,
  onClose,
}: {
  info: SessionInfo;
  request: Extract<FeatureRequest, { kind: "sync" }>;
  onClose: () => void;
}) {
  const [connections, setConnections] = useState<ConnectionSummary[]>([]);
  const [source, setSource] = useState<SideState>(emptySide);
  const [dest, setDest] = useState<SideState>(emptySide);
  const [ask, setAsk] = useState<{ which: Which; conn: ConnectionSummary } | null>(null);

  const [tables, setTables] = useState<DbObject[] | null>(null);
  const [tablesError, setTablesError] = useState<string | null>(null);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [filter, setFilter] = useState("");
  const [createMissing, setCreateMissing] = useState(false);

  const [plan, setPlan] = useState<Plan | null>(null);
  const [planError, setPlanError] = useState<string | null>(null);
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const [danger, setDanger] = useState(false);
  const [confirm, setConfirm] = useState("");
  const [backupLocal, setBackupLocal] = useState(false);
  const [allowBig, setAllowBig] = useState(false);
  const [phase, setPhase] = useState<Phase>({ kind: "setup" });

  // Sessions opened here, closed when the side changes or the dialog closes.
  const opened = useRef<Record<Which, string | null>>({ source: null, dest: null });
  const seq = useRef<Record<Which, number>>({ source: 0, dest: 0 });
  const alive = useRef(true);
  const prefilled = useRef(false);

  const setSide = (which: Which, update: (s: SideState) => SideState) =>
    (which === "source" ? setSource : setDest)(update);

  const forgetPlan = () => {
    setPlan(null);
    setPlanError(null);
    setDanger(false);
    setConfirm("");
    setAllowBig(false);
    setExpanded(new Set());
  };

  async function openSide(which: Which, id: string, password?: string) {
    const token = ++seq.current[which];
    const prev = opened.current[which];
    opened.current[which] = null;
    if (prev) void syncApi.close(prev).catch(() => {});
    forgetPlan();
    setSide(which, () => ({ ...emptySide, connId: id, loading: !!id }));
    if (which === "source") setTables(null);
    if (!id) return;
    try {
      const end = await syncApi.open(id, password);
      if (!alive.current || token !== seq.current[which]) {
        void syncApi.close(end.sessionId).catch(() => {});
        return;
      }
      opened.current[which] = end.sessionId;
      const wanted = which === "source" && id === info.connection.id ? (request.database ?? info.server.database) : null;
      setSide(which, (s) => ({ ...s, end, database: defaultDatabase(end, wanted), loading: false }));
    } catch (err) {
      if (token !== seq.current[which] || !alive.current) return;
      const text = errorText(err);
      const conn = connections.find((c) => c.id === id) ?? (await api.list().catch(() => [])).find((c) => c.id === id);
      if (text === "PASSWORD_REQUIRED" && conn) {
        setSide(which, (s) => ({ ...s, loading: false }));
        setAsk({ which, conn });
      } else {
        setSide(which, (s) => ({ ...s, loading: false, error: text }));
      }
    }
  }

  // Saved connections; the source starts as this window's connection.
  useEffect(() => {
    alive.current = true;
    void api.list().then((list) => {
      if (alive.current) setConnections(list);
    });
    void openSide("source", info.connection.id);
    return () => {
      alive.current = false;
      for (const which of ["source", "dest"] as Which[]) {
        const id = opened.current[which];
        opened.current[which] = null;
        if (id) void syncApi.close(id).catch(() => {});
      }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // The source database's tables. The first list is ticked from the request: the given tables,
  // or every table when a whole database was asked for.
  useEffect(() => {
    const end = source.end;
    if (!end || !source.database) return;
    let live = true;
    setTables(null);
    setTablesError(null);
    metaApi
      .objects(end.sessionId, source.database)
      .then((objects) => {
        if (!live) return;
        const list = objects.filter((o) => o.kind === "table");
        setTables(list);
        const names = new Set(list.map((o) => o.name));
        if (!prefilled.current) {
          prefilled.current = true;
          const wanted = request.tables ?? (request.database ? [...names] : []);
          setSelected(new Set(wanted.filter((t) => names.has(t))));
        } else {
          setSelected((prev) => new Set([...prev].filter((t) => names.has(t))));
        }
      })
      .catch((err) => {
        if (live) setTablesError(errorText(err));
      });
    return () => {
      live = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [source.end, source.database]);

  // Progress of the running plan or apply.
  const runId = phase.kind === "planning" || phase.kind === "applying" ? phase.runId : null;
  useEffect(() => {
    if (!runId) return;
    const un = getCurrentWebviewWindow().listen<SyncProgress>("sync:progress", (e) => {
      if (e.payload.runId !== runId) return;
      setPhase((p) => ((p.kind === "planning" || p.kind === "applying") && p.runId === runId ? { ...p, progress: e.payload } : p));
    });
    return () => {
      void un.then((f) => f());
    };
  }, [runId]);

  const sourceFamily = source.end ? syncFamily(source.end.connection.engine) : null;
  const destConn = dest.end?.connection ?? null;
  const destColor = destConn?.color ?? "var(--text-3)";
  const remote = dest.end ? !dest.end.local : false;
  const sameTarget =
    !!source.end && !!dest.end && source.connId === dest.connId && source.database === dest.database;

  const visible = useMemo(() => {
    const f = filter.trim().toLowerCase();
    return (tables ?? []).filter((t) => !f || t.name.toLowerCase().includes(f));
  }, [tables, filter]);

  const usable = plan?.tables.filter((t) => t.status !== "refused") ?? [];
  const totals = usable.reduce(
    (a, t) => ({ insert: a.insert + t.counts.insert, update: a.update + t.counts.update, delete: a.delete + t.counts.delete }),
    { insert: 0, update: 0, delete: 0 },
  );
  const changes = totals.insert + totals.update + totals.delete + usable.filter((t) => t.status === "create").length;
  const big = usable.filter((t) => t.bigDelete);
  const destName = plan?.destination.name ?? (destConn ? displayName(destConn) : "");
  const confirmed = !remote || (danger && confirm.trim() === destName);
  const running = phase.kind === "planning" || phase.kind === "applying";
  const canPlan =
    !running && !!source.end && !!dest.end && !!source.database && !!dest.database && selected.size > 0 && !sameTarget;
  const canApply = !running && !!plan && changes > 0 && confirmed && (big.length === 0 || allowBig);
  const backup = remote || backupLocal;

  async function runPlan() {
    if (!source.end || !dest.end) return;
    const id = crypto.randomUUID();
    forgetPlan();
    setPhase({ kind: "planning", runId: id, progress: null });
    try {
      const p = await syncApi.plan({
        runId: id,
        sourceSession: source.end.sessionId,
        sourceDatabase: source.database,
        destSession: dest.end.sessionId,
        destDatabase: dest.database,
        tables: [...selected].sort((a, b) => a.localeCompare(b)),
        createMissing,
      });
      if (!alive.current) return;
      setPlan(p);
      setPhase({ kind: "setup" });
    } catch (err) {
      if (!alive.current) return;
      const text = errorText(err);
      setPlanError(text === "Cancelled." ? null : text);
      setPhase({ kind: "setup" });
    }
  }

  async function runApply() {
    if (!plan) return;
    const id = crypto.randomUUID();
    setPhase({ kind: "applying", runId: id, progress: null, cancelling: false });
    try {
      const result = await syncApi.apply({
        runId: id,
        planId: plan.planId,
        danger: remote && danger,
        confirm: remote ? confirm : null,
        backup,
        allowBigDeletes: allowBig,
      });
      if (alive.current) setPhase({ kind: "done", result });
    } catch (err) {
      if (alive.current) setPhase({ kind: "failed", message: errorText(err) });
    }
  }

  const close = () => {
    // An apply in progress finishes or rolls back first (Cancel stops it).
    if (phase.kind === "applying") return;
    if (phase.kind === "planning") void syncApi.cancel(phase.runId);
    onClose();
  };

  const toggle = (name: string) => {
    forgetPlan();
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(name)) next.delete(name);
      else next.add(name);
      return next;
    });
  };

  const sidePicker = (which: Which, side: SideState) => {
    const choices = connections.filter((c) => c.engine !== "postgres");
    return (
      <div className="sync-side">
        <div className="sync-side-label">{which === "source" ? "Source (read)" : "Destination (written)"}</div>
        <select
          className="input"
          value={side.connId}
          disabled={running}
          onChange={(e) => void openSide(which, e.target.value)}
          aria-label={which === "source" ? "Source connection" : "Destination connection"}
        >
          {which === "dest" && <option value="">Choose a connection…</option>}
          {choices.map((c) => {
            const fam = syncFamily(c.engine);
            const off = !fam || (which === "dest" && !!sourceFamily && fam !== sourceFamily);
            const tag = tagInfo(c.tag);
            return (
              <option key={c.id} value={c.id} disabled={off}>
                {displayName(c)}
                {tag ? ` · ${tag.short}` : ""}
                {!fam ? " (can't be synced)" : off ? " (different kind of database)" : ""}
              </option>
            );
          })}
        </select>
        <select
          className="input"
          value={side.database}
          disabled={running || !side.end}
          onChange={(e) => {
            const v = e.target.value;
            forgetPlan();
            setSide(which, (s) => ({ ...s, database: v }));
          }}
          aria-label={which === "source" ? "Source database" : "Destination database"}
        >
          {!side.end && <option value="">{side.loading ? "Connecting…" : "—"}</option>}
          {side.end?.databases.map((d) => (
            <option key={d} value={d}>
              {d}
            </option>
          ))}
        </select>
        {side.error && <div className="notice error">{side.error}</div>}
      </div>
    );
  };

  const endBadge = (end: SyncEnd | null, database: string, placeholder: string, isDest = false) =>
    end ? (
      <span className={isDest ? "sync-end dest" : "sync-end"}>
        <span className="sync-dot" style={{ background: end.connection.color }} />
        <span className="sync-end-name">{displayName(end.connection)}</span>
        <span className="sync-end-db">{database || "—"}</span>
      </span>
    ) : (
      <span className="sync-end muted">{placeholder}</span>
    );

  const footer = (() => {
    if (phase.kind === "done" || phase.kind === "failed") {
      return (
        <>
          <span className="spacer" />
          <button
            className="btn"
            onClick={() => {
              forgetPlan();
              setPhase({ kind: "setup" });
            }}
          >
            Back
          </button>
          <button className="btn primary" onClick={onClose}>
            Close
          </button>
        </>
      );
    }
    if (phase.kind === "planning" || phase.kind === "applying") {
      const p = phase.progress;
      const what = phase.kind === "planning" ? "Comparing" : "Applying";
      return (
        <>
          <span className="muted small sync-progress">
            {p ? `${what} ${p.table} (${p.index} of ${p.tables}), ${compactCount(p.rows)} rows read…` : `${what}…`}
          </span>
          <span className="spacer" />
          <button
            className="btn"
            disabled={phase.kind === "applying" && phase.cancelling}
            onClick={() => {
              void syncApi.cancel(phase.runId);
              if (phase.kind === "applying") setPhase({ ...phase, cancelling: true });
            }}
          >
            {phase.kind === "applying" && phase.cancelling ? "Rolling back…" : "Cancel"}
          </button>
        </>
      );
    }
    return (
      <>
        <span className="muted small">{plan ? "Apply runs in one transaction." : "Plan first: nothing is written."}</span>
        <span className="spacer" />
        <button className="btn" onClick={close}>
          Close
        </button>
        <button className={plan ? "btn" : "btn primary"} disabled={!canPlan} onClick={() => void runPlan()}>
          {plan ? "Plan again" : "Plan"}
        </button>
        {plan && (
          <button className={remote ? "btn sync-danger-btn" : "btn primary"} disabled={!canApply} onClick={() => void runApply()}>
            Apply to {destName}
          </button>
        )}
      </>
    );
  })();

  return (
    <>
      <Dialog title="Sync tables" onClose={close} width={820} footer={footer}>
        <div className="sync">
          <div className="sync-direction" style={{ ["--sync-dest" as string]: destColor }}>
            {endBadge(source.end, source.database, "Source")}
            <span className="sync-arrow" aria-label="to">
              →
            </span>
            {endBadge(dest.end, dest.database, "Choose a destination", true)}
            {dest.end && <span className={remote ? "sync-pill remote" : "sync-pill"}>{remote ? "REMOTE" : "LOCAL"}</span>}
          </div>

          {phase.kind === "done" ? (
            <ResultView result={phase.result} />
          ) : phase.kind === "failed" ? (
            <div className="notice error">{phase.message}</div>
          ) : (
            <>
              <div className="sync-sides">
                {sidePicker("source", source)}
                <span className="sync-sides-arrow" aria-hidden="true">
                  →
                </span>
                {sidePicker("dest", dest)}
              </div>
              {sameTarget && <div className="notice error">The source and the destination are the same database.</div>}

              <div className="form-section">
                <div className="form-section-head">
                  <span>Tables ({selected.size} of {tables?.length ?? 0})</span>
                  <span className="inline">
                    <button
                      className="link-btn"
                      disabled={running}
                      onClick={() => {
                        forgetPlan();
                        setSelected(new Set((tables ?? []).map((t) => t.name)));
                      }}
                    >
                      All
                    </button>
                    <button
                      className="link-btn"
                      disabled={running}
                      onClick={() => {
                        forgetPlan();
                        setSelected(new Set());
                      }}
                    >
                      None
                    </button>
                  </span>
                </div>
                <input
                  className="input"
                  placeholder="Filter tables"
                  value={filter}
                  onChange={(e) => setFilter(e.target.value)}
                  disabled={!tables?.length}
                />
                <div className="sync-tables">
                  {tablesError && <div className="sync-empty">{tablesError}</div>}
                  {!tablesError && tables === null && <div className="sync-empty">{source.end ? "Loading…" : "Choose the source."}</div>}
                  {tables?.length === 0 && <div className="sync-empty">No tables in this database.</div>}
                  {visible.map((t) => (
                    <label key={t.name} className="sync-table">
                      <input type="checkbox" checked={selected.has(t.name)} disabled={running} onChange={() => toggle(t.name)} />
                      <span className="sync-table-name">{t.name}</span>
                      {t.rows != null && <span className="sync-rows">~{compactCount(t.rows)}</span>}
                    </label>
                  ))}
                </div>
                <label className="check">
                  <input
                    type="checkbox"
                    checked={createMissing}
                    disabled={running}
                    onChange={(e) => {
                      forgetPlan();
                      setCreateMissing(e.target.checked);
                    }}
                  />
                  Create missing tables in the destination (from the source's definition)
                </label>
              </div>

              {planError && <div className="notice error">{planError}</div>}
              {plan && (
                <PlanView
                  plan={plan}
                  expanded={expanded}
                  onToggle={(t) =>
                    setExpanded((prev) => {
                      const next = new Set(prev);
                      if (next.has(t)) next.delete(t);
                      else next.add(t);
                      return next;
                    })
                  }
                />
              )}

              {plan && changes === 0 && usable.length > 0 && (
                <div className="notice ok">The destination already matches the source. Nothing to apply.</div>
              )}

              {plan && changes > 0 && big.length > 0 && (
                <div className="sync-warning">
                  <strong>Big deletes.</strong>
                  {big.map((t) => (
                    <div key={t.table}>
                      {t.table} would lose {t.counts.delete.toLocaleString()} of its {t.counts.destRows.toLocaleString()} rows
                      {t.counts.delete === t.counts.destRows ? " (all of them)" : ` (${Math.round((t.counts.delete / Math.max(1, t.counts.destRows)) * 100)}%)`}.
                    </div>
                  ))}
                  <label className="check">
                    <input type="checkbox" checked={allowBig} onChange={(e) => setAllowBig(e.target.checked)} />
                    I understand these rows will be deleted from {destName}
                  </label>
                </div>
              )}

              {plan && changes > 0 && remote && (
                <div className={danger ? "sync-danger on" : "sync-danger"}>
                  <label className="check sync-danger-toggle">
                    <input
                      type="checkbox"
                      checked={danger}
                      onChange={(e) => {
                        setDanger(e.target.checked);
                        setConfirm("");
                      }}
                    />
                    Danger mode: write to a remote database
                  </label>
                  {!danger && (
                    <p className="small">
                      {destName} isn't a local copy: it's on another computer, behind a tunnel or port on localhost, or tagged
                      as production. Writing to it is off unless you turn on Danger mode. If it really is a copy on this
                      computer, tag its connection Local.
                    </p>
                  )}
                  {danger && (
                    <>
                      <p className="small">
                        You are about to change <strong>{plan.destination.name}</strong> ({plan.destination.place}), database{" "}
                        <strong>{plan.destination.database}</strong>, to match {plan.source.name}. It will{" "}
                        <strong>delete {plural(totals.delete, "row")}</strong>, insert {plural(totals.insert, "row")} and update{" "}
                        {plural(totals.update, "row")}. The affected tables are backed up first.
                      </p>
                      <label className="sync-confirm">
                        <span className="small">Type {plan.destination.name} to confirm</span>
                        <input
                          className="input mono"
                          value={confirm}
                          onChange={(e) => setConfirm(e.target.value)}
                          autoComplete="off"
                          spellCheck={false}
                        />
                      </label>
                    </>
                  )}
                </div>
              )}

              {plan && changes > 0 && (
                <label className="check">
                  <input type="checkbox" checked={backup} disabled={remote} onChange={(e) => setBackupLocal(e.target.checked)} />
                  Back up the destination tables first{remote ? " (always on for remote destinations)" : ""}
                </label>
              )}
            </>
          )}
        </div>
      </Dialog>

      {ask && (
        <PasswordDialog
          name={displayName(ask.conn)}
          onClose={() => {
            setSide(ask.which, (s) => ({ ...s, error: "The password is needed to connect." }));
            setAsk(null);
          }}
          onSubmit={(pw) => {
            const { which, conn } = ask;
            setAsk(null);
            void openSide(which, conn.id, pw);
          }}
        />
      )}
    </>
  );
}

function statusText(t: TablePlan): string {
  if (t.status === "refused") return "Can't sync";
  if (t.status === "create") return "Create";
  return t.counts.insert + t.counts.update + t.counts.delete === 0 ? "Same" : "Sync";
}

function PlanView({ plan, expanded, onToggle }: { plan: Plan; expanded: Set<string>; onToggle: (table: string) => void }) {
  return (
    <div className="sync-plan">
      <table>
        <thead>
          <tr>
            <th>Table</th>
            <th>Status</th>
            <th className="num">Insert</th>
            <th className="num">Update</th>
            <th className="num">Delete</th>
            <th className="num">Unchanged</th>
          </tr>
        </thead>
        <tbody>
          {plan.tables.map((t) => {
            const hasSamples = t.samples.insert.length + t.samples.update.length + t.samples.delete.length > 0;
            const open = expanded.has(t.table);
            return (
              <Fragment key={t.table}>
                <tr className={t.status === "refused" ? "refused" : undefined}>
                  <td>
                    {hasSamples ? (
                      <button className="link-btn sync-expand" onClick={() => onToggle(t.table)} aria-expanded={open}>
                        {open ? "▾" : "▸"} {t.table}
                      </button>
                    ) : (
                      <span className="sync-noexpand">{t.table}</span>
                    )}
                  </td>
                  <td>{statusText(t)}</td>
                  {t.status === "refused" ? (
                    <td colSpan={4} className="sync-reason">
                      {t.reason}
                    </td>
                  ) : (
                    <>
                      <td className="num">{t.counts.insert.toLocaleString()}</td>
                      <td className="num">{t.counts.update.toLocaleString()}</td>
                      <td className={t.bigDelete ? "num sync-bad" : "num"}>{t.counts.delete.toLocaleString()}</td>
                      <td className="num">{t.counts.unchanged.toLocaleString()}</td>
                    </>
                  )}
                </tr>
                {(t.warnings.length > 0 || t.exact) && t.status !== "refused" && (
                  <tr className="sync-notes">
                    <td colSpan={6}>
                      {t.warnings.map((w) => (
                        <div key={w}>{w}</div>
                      ))}
                      {t.exact && <div>Its key isn't sorted byte by byte on the server, so it was read the slower, exact way.</div>}
                    </td>
                  </tr>
                )}
                {open && (
                  <tr className="sync-samples">
                    <td colSpan={6}>
                      <SampleList title="Inserted" keys={t.keys} samples={t.samples.insert} count={t.counts.insert} />
                      <SampleList title="Updated" keys={t.keys} samples={t.samples.update} count={t.counts.update} />
                      <SampleList title="Deleted" keys={t.keys} samples={t.samples.delete} count={t.counts.delete} />
                    </td>
                  </tr>
                )}
              </Fragment>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

const cell = (v: string | null | undefined) => (v === null || v === undefined ? "NULL" : v);

function SampleList({ title, keys, samples, count }: { title: string; keys: string[]; samples: Sample[]; count: number }) {
  if (samples.length === 0) return null;
  return (
    <div className="sync-sample-group">
      <div className="sync-sample-title">
        {title} ({samples.length < count ? `first ${samples.length} of ${count.toLocaleString()}` : count.toLocaleString()})
      </div>
      {samples.map((s, i) => (
        <div key={i} className="sync-sample">
          <span className="sync-sample-key">{keys.map((k, j) => `${k} = ${cell(s.key[j])}`).join(", ")}</span>
          {s.values.map((v) => (
            <span key={v.column} className="sync-sample-value">
              {v.column}:{" "}
              {"before" in v && "after" in v ? (
                <>
                  <del>{cell(v.before)}</del> → <ins>{cell(v.after)}</ins>
                </>
              ) : (
                cell("after" in v ? v.after : v.before)
              )}
            </span>
          ))}
        </div>
      ))}
    </div>
  );
}

function ResultView({ result }: { result: ApplyResult }) {
  const t = result.tables.reduce(
    (a, r) => ({ insert: a.insert + r.counts.insert, update: a.update + r.counts.update, delete: a.delete + r.counts.delete }),
    { insert: 0, update: 0, delete: 0 },
  );
  return (
    <div className="sync-result">
      <div className="notice ok">
        Synced {plural(result.tables.length, "table")}: {plural(t.insert, "row")} inserted, {t.update.toLocaleString()} updated,{" "}
        {t.delete.toLocaleString()} deleted.
      </div>
      <div className="sync-plan">
        <table>
          <thead>
            <tr>
              <th>Table</th>
              <th className="num">Inserted</th>
              <th className="num">Updated</th>
              <th className="num">Deleted</th>
              <th className="num">Rows now</th>
            </tr>
          </thead>
          <tbody>
            {result.tables.map((r) => (
              <tr key={r.table}>
                <td>
                  {r.table}
                  {r.created ? <span className="muted"> (created)</span> : null}
                </td>
                <td className="num">{r.counts.insert.toLocaleString()}</td>
                <td className="num">{r.counts.update.toLocaleString()}</td>
                <td className="num">{r.counts.delete.toLocaleString()}</td>
                <td className="num">{r.counts.sourceRows.toLocaleString()}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {result.backup && (
        <div className="sync-backup">
          <span className="small">Backup made before the sync:</span>
          <code className="sync-path">{result.backup}</code>
          <span className="inline">
            <button className="btn" onClick={() => void navigator.clipboard.writeText(result.backup ?? "")}>
              Copy path
            </button>
            <button className="btn" onClick={() => void syncApi.openBackups()}>
              Show folder
            </button>
          </span>
        </div>
      )}
      {result.historyError && <div className="notice error">The sync worked, but its history entry wasn't saved: {result.historyError}</div>}
    </div>
  );
}
