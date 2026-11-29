import { useEffect, useMemo, useState } from "react";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { open as openFile } from "@tauri-apps/plugin-dialog";
import { api as connApi, displayName, errorText, type ConnectionSummary, type SessionInfo } from "../../lib/connections";
import { metaApi } from "../../lib/meta";
import { Dialog } from "../../shell/Dialog";
import { PencilIcon, PlusIcon, TrashIcon } from "../../shell/Icons";
import type { FeatureRequest } from "../host";
import {
  backupApi,
  DAYS,
  DEFAULT_PATTERN,
  describeSchedule,
  humanSize,
  nextRun,
  whenText,
  type BackupList,
  type Job,
  type JobView,
  type Schedule,
} from "./api";
import "./backup.css";

type Props = { info: SessionInfo; request: Extract<FeatureRequest, { kind: "backup" }>; onClose: () => void };

/** Scheduled local backups: the jobs, their last result and next run, add / edit / run now. */
export function BackupDialog({ info, request, onClose }: Props) {
  const [list, setList] = useState<BackupList | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [editing, setEditing] = useState<Job | null>(null);
  const [running, setRunning] = useState<Record<string, string>>({});
  const [confirmDelete, setConfirmDelete] = useState<string | null>(null);
  const [log, setLog] = useState<string | null>(null);

  async function reload() {
    try {
      setList(await backupApi.list());
    } catch (e) {
      setError(errorText(e));
    }
  }

  useEffect(() => {
    void reload();
    // Progress of "Run now" in this window, one line per step.
    const un = getCurrentWebviewWindow().listen<{ jobId: string; text: string }>("backup:progress", (e) =>
      setRunning((r) => (e.payload.jobId in r ? { ...r, [e.payload.jobId]: e.payload.text } : r)),
    );
    return () => {
      void un.then((f) => f());
    };
  }, []);

  function newJob(): Job {
    const c = info.connection;
    const database = request.database ?? (c.engine === "sqlite" ? "main" : c.database || info.server.database || "");
    return {
      id: "",
      name: database ? `${database} backup` : "Backup",
      connectionId: c.id,
      databases: database ? [database] : [],
      tables: [],
      includeData: true,
      schedule: { kind: "daily", time: "02:00" },
      folder: "",
      pattern: DEFAULT_PATTERN,
      gzip: true,
      keep: 7,
      enabled: true,
    };
  }

  async function runNow(v: JobView) {
    const id = v.job.id;
    setRunning((r) => ({ ...r, [id]: "Starting…" }));
    setNote(null);
    setError(null);
    try {
      const out = await backupApi.run(id);
      const removed = out.removed ? `\nRemoved ${out.removed} older backup${out.removed === 1 ? "" : "s"}.` : "";
      if (out.ok) setNote(`${v.job.name}: done.\n${out.message}${removed}`);
      else setError(`${v.job.name} failed.\n${out.message}`);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setRunning((r) => {
        const { [id]: _, ...rest } = r;
        return rest;
      });
      void reload();
    }
  }

  async function remove(id: string) {
    setConfirmDelete(null);
    try {
      const warn = await backupApi.remove(id);
      setNote(warn ?? "Backup job deleted. Its files were kept.");
      void reload();
    } catch (e) {
      setError(errorText(e));
    }
  }

  async function toggleLog() {
    if (log !== null) return setLog(null);
    try {
      setLog((await backupApi.log()) || "No backups have run yet.");
    } catch (e) {
      setError(errorText(e));
    }
  }

  if (editing) {
    return (
      <JobForm
        info={info}
        initial={editing}
        list={list}
        onCancel={() => setEditing(null)}
        onSaved={(message) => {
          setEditing(null);
          setNote(message);
          setError(null);
          void reload();
        }}
      />
    );
  }

  const footer = (
    <>
      <button className="btn" onClick={() => setEditing(newJob())}>
        <span className="inline">
          <PlusIcon /> Add Backup
        </span>
      </button>
      <button className="link-btn" onClick={() => void toggleLog()}>
        {log === null ? "Show run log" : "Hide run log"}
      </button>
      <span className="spacer" />
      <button className="btn primary" onClick={onClose}>
        Close
      </button>
    </>
  );

  return (
    <Dialog title="Scheduled Backups" onClose={onClose} footer={footer} width={720}>
      {list?.scheduler === "none" && (
        <div className="notice">Scheduling needs Windows or macOS here. Jobs can still run with Run now or `tb backup run`.</div>
      )}
      {error && <div className="notice error">{error}</div>}
      {note && <div className="notice ok">{note}</div>}
      {!list ? null : list.jobs.length === 0 ? (
        <div className="bk-empty">
          <p>No scheduled backups yet.</p>
          <p className="muted small">
            A backup saves a database as a SQL script (MongoDB: a folder of JSON files) on this computer, on a schedule, even
            while Tableboat is closed.
          </p>
        </div>
      ) : (
        <div className="bk-list">
          {list.jobs.map((v) => (
            <JobRow
              key={v.job.id}
              v={v}
              scheduler={list.scheduler}
              progress={running[v.job.id]}
              confirming={confirmDelete === v.job.id}
              onRun={() => void runNow(v)}
              onEdit={() => setEditing(v.job)}
              onFolder={() => backupApi.openFolder(v.job.id).catch((e) => setError(errorText(e)))}
              onDelete={() => setConfirmDelete(v.job.id)}
              onConfirmDelete={(yes) => (yes ? void remove(v.job.id) : setConfirmDelete(null))}
            />
          ))}
        </div>
      )}
      {log !== null && <pre className="bk-log">{log}</pre>}
    </Dialog>
  );
}

function JobRow(props: {
  v: JobView;
  scheduler: BackupList["scheduler"];
  progress?: string;
  confirming: boolean;
  onRun: () => void;
  onEdit: () => void;
  onFolder: () => void;
  onDelete: () => void;
  onConfirmDelete: (yes: boolean) => void;
}) {
  const { v, progress } = props;
  const { job, state } = v;
  // launchd counts "every N hours" from when it loaded the job: no exact time to show there.
  const known = props.scheduler === "windows" || (props.scheduler === "macos" && job.schedule.kind !== "hourly");
  const next = known && job.enabled && !v.problem ? nextRun(job.schedule) : null;
  const status =
    state.lastOk === null || state.lastRun === null ? (
      <span className="muted">Not run yet</span>
    ) : (
      <span className={state.lastOk ? "bk-ok" : "bk-failed"} title={state.lastMessage ?? ""}>
        {state.lastOk ? "OK" : "Failed"} · {whenText(new Date(state.lastRun * 1000))}
        {state.lastOk && state.lastSize !== null ? ` · ${humanSize(state.lastSize)}` : ""}
      </span>
    );
  return (
    <div className="bk-row">
      <div className="bk-main">
        <div className="bk-name">
          {job.name}
          {!job.enabled && <span className="conn-flag">OFF</span>}
        </div>
        <div className="bk-meta">
          {v.connectionName} · {job.databases.join(", ")}
          {job.tables.length > 0 ? ` (${job.tables.length} table${job.tables.length === 1 ? "" : "s"})` : ""} ·{" "}
          {describeSchedule(job.schedule)}
          {next ? ` · next ${whenText(next)}` : ""}
        </div>
        <div className="bk-meta">{progress ? <span className="bk-progress">{progress}</span> : status}</div>
        {v.problem && <div className="bk-failed bk-meta">{v.problem}</div>}
        {state.lastOk === false && state.lastMessage && <div className="bk-error">{state.lastMessage}</div>}
        {props.confirming && (
          <div className="notice bk-confirm">
            <span>Delete this job and its scheduled task? Backup files already made are kept.</span>
            <span className="inline">
              <button className="btn" onClick={() => props.onConfirmDelete(false)}>
                Cancel
              </button>
              <button className="btn primary" onClick={() => props.onConfirmDelete(true)}>
                Delete
              </button>
            </span>
          </div>
        )}
      </div>
      <div className="bk-actions">
        <button className="btn" onClick={props.onRun} disabled={!!progress || !!v.problem}>
          {progress ? "Running…" : "Run Now"}
        </button>
        <button className="btn" onClick={props.onFolder} title={v.folder}>
          Open Folder
        </button>
        <button className="icon-btn bk-icon" title="Edit" aria-label="Edit" onClick={props.onEdit} disabled={!!progress}>
          <PencilIcon />
        </button>
        <button className="icon-btn bk-icon" title="Delete" aria-label="Delete" onClick={props.onDelete} disabled={!!progress}>
          <TrashIcon />
        </button>
      </div>
    </div>
  );
}

const splitList = (s: string) =>
  s
    .split(",")
    .map((x) => x.trim())
    .filter(Boolean);

function JobForm({
  info,
  initial,
  list,
  onCancel,
  onSaved,
}: {
  info: SessionInfo;
  initial: Job;
  list: BackupList | null;
  onCancel: () => void;
  onSaved: (message: string) => void;
}) {
  const [job, setJob] = useState<Job>(initial);
  const [connections, setConnections] = useState<ConnectionSummary[]>([]);
  const [databases, setDatabases] = useState<string[] | null>(null);
  const [tablesText, setTablesText] = useState(initial.tables.join(", "));
  const [dbText, setDbText] = useState(initial.databases.join(", "));
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const set = (patch: Partial<Job>) => setJob((j) => ({ ...j, ...patch }));

  useEffect(() => {
    void connApi.list().then(setConnections, () => setConnections([]));
  }, []);

  // The current connection's databases come from its open session; others are typed in.
  const sameConnection = job.connectionId === info.connection.id;
  useEffect(() => {
    if (!sameConnection) return setDatabases(null);
    metaApi.databases(info.sessionId).then(setDatabases, () => setDatabases(null));
  }, [sameConnection, info.sessionId]);

  const conn = connections.find((c) => c.id === job.connectionId);
  const blocked =
    conn && !conn.savePassword && conn.engine !== "sqlite"
      ? `"${displayName(conn)}" asks for its password every time, so a backup can't run on its own. Edit the connection and save its password first.`
      : null;
  const mongo = (conn?.engine ?? info.connection.engine) === "mongodb";
  const chosen = databases ? job.databases : splitList(dbText);
  const defaultFolder = list ? `${list.defaultBase}${list.defaultBase.includes("\\") ? "\\" : "/"}<connection>${list.defaultBase.includes("\\") ? "\\" : "/"}<database>` : "";

  const preview = useMemo(() => {
    const d = new Date();
    const pad = (n: number) => String(n).padStart(2, "0");
    const date = `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}`;
    const time = `${pad(d.getUTCHours())}${pad(d.getUTCMinutes())}${pad(d.getUTCSeconds())}Z`;
    const stem = job.pattern
      .replace(/\{timestamp\}/g, `${date}_${time}`)
      .replace(/\{date\}/g, date)
      .replace(/\{time\}/g, time)
      .replace(/\{connection\}/g, displayName(conn ?? info.connection))
      .replace(/\{database\}/g, chosen[0] ?? "database");
    return mongo ? `${stem}/  (a folder, one ${job.gzip ? ".json.gz" : ".json"} file per collection)` : `${stem}${job.gzip ? ".sql.gz" : ".sql"}`;
  }, [job.pattern, job.gzip, conn, chosen, mongo, info.connection]);

  function setSchedule(kind: Schedule["kind"]) {
    const time = "time" in job.schedule ? job.schedule.time : "02:00";
    if (kind === "daily") set({ schedule: { kind, time } });
    if (kind === "weekly") set({ schedule: { kind, time, days: [1] } });
    if (kind === "hourly") set({ schedule: { kind, every: 6, start: "00:00" } });
  }

  function toggleDb(name: string) {
    set({ databases: job.databases.includes(name) ? job.databases.filter((d) => d !== name) : [...job.databases, name] });
  }

  async function browse() {
    const picked = await openFile({ title: "Backup folder", directory: true, multiple: false });
    if (typeof picked === "string") set({ folder: picked });
  }

  async function save() {
    setSaving(true);
    setError(null);
    try {
      const out = await backupApi.save({ ...job, databases: chosen, tables: chosen.length === 1 ? splitList(tablesText) : [] });
      onSaved(out.note ?? (job.enabled ? `Saved. "${job.name}" runs ${describeSchedule(job.schedule).toLowerCase()}.` : `Saved. "${job.name}" is off.`));
    } catch (e) {
      setError(errorText(e));
      setSaving(false);
    }
  }

  const footer = (
    <>
      <span className="spacer" />
      <button className="btn" onClick={onCancel}>
        Cancel
      </button>
      <button className="btn primary" onClick={() => void save()} disabled={saving || !!blocked || chosen.length === 0 || !job.name.trim()}>
        {saving ? "Saving…" : "Save"}
      </button>
    </>
  );

  const s = job.schedule;
  return (
    <Dialog title={initial.id ? "Edit Backup" : "New Backup"} onClose={onCancel} footer={footer} width={600}>
      <div className="conn-form">
        {error && <div className="notice error">{error}</div>}
        <div className="form-row">
          <label className="form-label">Name</label>
          <input className="input" value={job.name} onChange={(e) => set({ name: e.target.value })} />
        </div>
        <div className="form-row">
          <label className="form-label">Connection</label>
          <select className="input" value={job.connectionId} onChange={(e) => set({ connectionId: e.target.value, databases: [] })}>
            {connections.length === 0 && <option value={job.connectionId}>{displayName(info.connection)}</option>}
            {connections
              .filter((c) => c.engine !== "postgres")
              .map((c) => (
                <option key={c.id} value={c.id}>
                  {displayName(c)}
                  {c.tag ? ` (${c.tag})` : ""}
                </option>
              ))}
          </select>
        </div>
        {blocked && <div className="notice error">{blocked}</div>}
        <div className="form-row bk-top">
          <label className="form-label">Databases</label>
          <div className="form-field">
            {databases ? (
              <div className="bk-dbs">
                {databases.map((d) => (
                  <label key={d} className="check">
                    <input type="checkbox" checked={job.databases.includes(d)} onChange={() => toggleDb(d)} />
                    <span className="mono-text">{d}</span>
                  </label>
                ))}
              </div>
            ) : (
              <input className="input mono" placeholder="shop, crm" value={dbText} onChange={(e) => setDbText(e.target.value)} />
            )}
          </div>
        </div>
        {chosen.length === 1 && (
          <div className="form-row">
            <label className="form-label">{mongo ? "Collections" : "Tables"}</label>
            <input
              className="input mono"
              placeholder="All (or list them: users, orders)"
              value={tablesText}
              onChange={(e) => setTablesText(e.target.value)}
            />
          </div>
        )}
        <div className="form-row">
          <span />
          <label className="check">
            <input type="checkbox" checked={job.includeData} onChange={(e) => set({ includeData: e.target.checked })} />
            Include the data (off: structure only)
          </label>
        </div>

        <div className="form-section-head">Schedule</div>
        <div className="form-row">
          <label className="form-label">Runs</label>
          <div className="segmented" role="radiogroup" aria-label="Schedule">
            {(
              [
                ["daily", "Daily"],
                ["weekly", "Weekly"],
                ["hourly", "Every N hours"],
              ] as const
            ).map(([k, label]) => (
              <button key={k} role="radio" aria-checked={s.kind === k} className={s.kind === k ? "seg active" : "seg"} onClick={() => setSchedule(k)}>
                {label}
              </button>
            ))}
          </div>
        </div>
        {s.kind === "weekly" && (
          <div className="form-row">
            <label className="form-label">On</label>
            <div className="bk-days">
              {DAYS.map((d, i) => (
                <button
                  key={d}
                  className={s.days.includes(i) ? "seg active" : "seg"}
                  aria-pressed={s.days.includes(i)}
                  onClick={() =>
                    set({ schedule: { ...s, days: s.days.includes(i) ? s.days.filter((x) => x !== i) : [...s.days, i].sort() } })
                  }
                >
                  {d}
                </button>
              ))}
            </div>
          </div>
        )}
        {s.kind === "hourly" ? (
          <div className="form-row">
            <label className="form-label">Every</label>
            <div className="inline">
              <input
                className="input port"
                type="number"
                min={1}
                max={24}
                value={s.every}
                onChange={(e) => set({ schedule: { ...s, every: Math.max(1, Math.min(24, Number(e.target.value) || 1)) } })}
              />
              <span>hours, starting at</span>
              <input className="input port" type="time" value={s.start} onChange={(e) => set({ schedule: { ...s, start: e.target.value } })} />
            </div>
          </div>
        ) : (
          <div className="form-row">
            <label className="form-label">At</label>
            <div className="inline">
              <input className="input port" type="time" value={s.time} onChange={(e) => set({ schedule: { ...s, time: e.target.value } })} />
              <span className="muted small">this computer's time</span>
            </div>
          </div>
        )}
        <div className="form-row">
          <span />
          <label className="check">
            <input type="checkbox" checked={job.enabled} onChange={(e) => set({ enabled: e.target.checked })} />
            Run on this schedule (off: only with Run Now)
          </label>
        </div>

        <div className="form-section-head">Files</div>
        <div className="form-row">
          <label className="form-label">Folder</label>
          <div className="inline">
            <input className="input mono" placeholder={defaultFolder} value={job.folder} onChange={(e) => set({ folder: e.target.value })} />
            <button className="btn" onClick={() => void browse()}>
              Browse…
            </button>
          </div>
        </div>
        <div className="form-row">
          <label className="form-label">File name</label>
          <input className="input mono" value={job.pattern} onChange={(e) => set({ pattern: e.target.value })} />
        </div>
        <div className="form-row">
          <span />
          <div className="muted small">
            {preview}
            <br />
            {"{database} {connection} {timestamp} {date} {time}"}; times in file names are UTC.
          </div>
        </div>
        <div className="form-row">
          <span />
          <label className="check">
            <input type="checkbox" checked={job.gzip} onChange={(e) => set({ gzip: e.target.checked })} />
            Compress (.gz)
          </label>
        </div>
        <div className="form-row">
          <label className="form-label">Keep</label>
          <div className="inline">
            <span>the last</span>
            <input
              className="input port"
              type="number"
              min={0}
              value={job.keep}
              onChange={(e) => set({ keep: Math.max(0, Math.floor(Number(e.target.value) || 0)) })}
            />
            <span className="muted small">{job.keep === 0 ? "keep all" : "per database; older backups made by this job are deleted"}</span>
          </div>
        </div>
      </div>
    </Dialog>
  );
}
