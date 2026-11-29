import { useId, useState } from "react";
import { TrashIcon, PlusIcon } from "../../shell/Icons";
import { FK_ACTIONS, TYPES, type Column, type ForeignKey, type Index } from "./api";
import {
  addColumn,
  commit,
  deleteTable,
  getState,
  moveColumn,
  newIndexName,
  removeColumn,
  renameTable,
  setForeignKeys,
  setIndexes,
  updateColumn,
  type DTable,
} from "./store";

interface Props {
  tabId: string;
  table: DTable;
  dialect: "mysql" | "sqlite";
  onClose: () => void;
}

/** The designer's side panel: the selected table's name, columns, foreign keys and indexes. */
export function Inspector({ tabId, table: t, dialect, onClose }: Props) {
  const listId = useId();
  const tables = () => getState(tabId).tables;
  const edit = (next: DTable[], field?: string) => commit(tabId, next, field ? `${t.key}:${field}` : undefined);
  const setColumn = (i: number, patch: Partial<Column>, field?: string) => edit(updateColumn(tables(), t.key, i, patch), field ? `col${i}:${field}` : undefined);
  // Renames are refused (the store returns the same list) while the name is taken.
  const renameTo = (next: DTable[], field: string) => {
    if (next === tables()) return false;
    edit(next, field);
    return true;
  };

  if (t.kind === "view" || t.locked) {
    return (
      <aside className="dg-inspector">
        <div className="dg-insp-head">
          <span className="dg-insp-title">{t.name}</span>
          <span className="spacer" />
          <button className="icon-btn small" title="Close" onClick={onClose}>
            ×
          </button>
        </div>
        <p className="muted small dg-insp-note">
          {t.locked ? `${t.locked} The designer leaves it as it is.` : "Views are shown for reference; change them in the SQL editor."}
        </p>
      </aside>
    );
  }

  const setFk = (i: number, patch: Partial<ForeignKey>) =>
    edit(setForeignKeys(tables(), t.key, t.foreignKeys.map((f, j) => (j === i ? { ...f, ...patch } : f))));
  const setIx = (i: number, patch: Partial<Index>, field?: string) =>
    edit(setIndexes(tables(), t.key, t.indexes.map((x, j) => (j === i ? { ...x, ...patch } : x))), field ? `ix${i}:${field}` : undefined);

  return (
    <aside className="dg-inspector">
      <datalist id={listId}>
        {TYPES[dialect].map((ty) => (
          <option key={ty} value={ty} />
        ))}
      </datalist>
      <div className="dg-insp-head">
        <NameInput
          className="input dg-insp-name"
          value={t.name}
          label="Table name"
          taken="Another table already has this name."
          onRename={(name) => renameTo(renameTable(tables(), t.key, name), "name")}
        />
        <button className="icon-btn danger" title="Delete this table (Delete)" onClick={() => edit(deleteTable(tables(), t.key))}>
          <TrashIcon />
        </button>
        <button className="icon-btn small" title="Close" onClick={onClose}>
          ×
        </button>
      </div>
      {t.rebuildBlocker && (
        <p className="muted small dg-insp-note">
          This table has {t.rebuildBlocker}. Renames, new nullable columns and indexes work; other column changes are refused because
          SQLite would have to rebuild the table.
        </p>
      )}

      <div className="dg-insp-section">
        <div className="dg-insp-label">Columns</div>
        <div className="dg-cols-head">
          <span>Name</span>
          <span>Type</span>
          <span title="NOT NULL">NN</span>
          <span title="Primary key">PK</span>
          <span title="Auto increment">AI</span>
          <span>Default</span>
          <span />
        </div>
        {t.columns.map((c, i) => {
          const locked = c.locked ?? undefined;
          return (
            <div key={i} className={`dg-col-edit${c.original === null && t.original !== null ? " added" : ""}`} title={locked}>
              <NameInput
                className="input mono"
                value={c.name}
                label="Column name"
                taken="Another column of this table already has this name."
                disabled={!!locked && dialect === "mysql"}
                onRename={(name) => renameTo(updateColumn(tables(), t.key, i, { name }), `col${i}:name`)}
              />
              <input
                className="input mono"
                value={c.typeName}
                list={listId}
                aria-label="Type"
                spellCheck={false}
                disabled={!!locked}
                onChange={(e) => setColumn(i, { typeName: e.target.value }, "type")}
              />
              <input type="checkbox" aria-label="Not null" disabled={!!locked} checked={!c.nullable} onChange={(e) => setColumn(i, { nullable: !e.target.checked })} />
              <input type="checkbox" aria-label="Primary key" disabled={!!locked} checked={t.primaryKey.includes(c.name)} onChange={(e) => setColumn(i, { primaryKey: e.target.checked })} />
              <input
                type="checkbox"
                aria-label="Auto increment"
                disabled={!!locked}
                checked={c.autoIncrement}
                onChange={(e) => setColumn(i, { autoIncrement: e.target.checked })}
              />
              <input
                className="input mono"
                value={c.default ?? ""}
                placeholder="none"
                aria-label="Default (SQL expression)"
                title="An SQL expression: 'text', 0, CURRENT_TIMESTAMP…"
                spellCheck={false}
                disabled={!!locked}
                onChange={(e) => setColumn(i, { default: e.target.value === "" ? null : e.target.value }, "default")}
              />
              <span className="dg-col-actions">
                <button className="icon-btn small" title="Move up" disabled={i === 0} onClick={() => edit(moveColumn(tables(), t.key, i, i - 1))}>
                  ↑
                </button>
                <button className="icon-btn small" title="Move down" disabled={i === t.columns.length - 1} onClick={() => edit(moveColumn(tables(), t.key, i, i + 1))}>
                  ↓
                </button>
                <button className="icon-btn small danger" title="Remove this column" onClick={() => edit(removeColumn(tables(), t.key, i))}>
                  ×
                </button>
              </span>
              {dialect === "mysql" && (
                <input
                  className="input dg-col-comment"
                  value={c.comment ?? ""}
                  placeholder="Comment"
                  aria-label="Comment"
                  disabled={!!locked}
                  onChange={(e) => setColumn(i, { comment: e.target.value === "" ? null : e.target.value }, "comment")}
                />
              )}
            </div>
          );
        })}
        <button className="btn small-btn dg-add" onClick={() => edit(addColumn(tables(), t.key, dialect))}>
          <PlusIcon size={13} /> Add column
        </button>
      </div>

      <div className="dg-insp-section">
        <div className="dg-insp-label">Foreign keys</div>
        {t.foreignKeys.length === 0 && (
          <p className="muted small">Drag the dot at the end of a column onto a column of another table to add one.</p>
        )}
        {t.foreignKeys.map((f, i) => (
          <div key={i} className="dg-fk-edit">
            <div className="dg-fk-text mono" title={f.name}>
              {f.columns.join(", ")} → {f.refTable}({f.refColumns.join(", ")})
            </div>
            <label className="dg-fk-action">
              <span>On delete</span>
              <select className="input" value={normAction(f.onDelete)} onChange={(e) => setFk(i, { onDelete: e.target.value })}>
                {FK_ACTIONS.map((a) => (
                  <option key={a}>{a}</option>
                ))}
              </select>
            </label>
            <label className="dg-fk-action">
              <span>On update</span>
              <select className="input" value={normAction(f.onUpdate)} onChange={(e) => setFk(i, { onUpdate: e.target.value })}>
                {FK_ACTIONS.map((a) => (
                  <option key={a}>{a}</option>
                ))}
              </select>
            </label>
            <button className="icon-btn small danger" title="Remove this foreign key" onClick={() => edit(setForeignKeys(tables(), t.key, t.foreignKeys.filter((_, j) => j !== i)))}>
              ×
            </button>
          </div>
        ))}
      </div>

      <div className="dg-insp-section">
        <div className="dg-insp-label">Indexes</div>
        {t.indexes.map((x, i) => (
          <div key={i} className="dg-ix-edit">
            <input className="input mono" value={x.name} aria-label="Index name" spellCheck={false} onChange={(e) => setIx(i, { name: e.target.value }, "name")} />
            <input
              className="input mono"
              value={x.columns.join(", ")}
              aria-label="Columns, separated by commas"
              title="Columns, separated by commas"
              spellCheck={false}
              onChange={(e) =>
                setIx(
                  i,
                  {
                    columns: e.target.value
                      .split(",")
                      .map((s) => s.trim())
                      .filter((s, j, all) => s !== "" || j === all.length - 1),
                  },
                  "cols",
                )
              }
            />
            <label className="check small">
              <input type="checkbox" checked={x.unique} onChange={(e) => setIx(i, { unique: e.target.checked })} /> Unique
            </label>
            <button className="icon-btn small danger" title="Remove this index" onClick={() => edit(setIndexes(tables(), t.key, t.indexes.filter((_, j) => j !== i)))}>
              ×
            </button>
          </div>
        ))}
        <button
          className="btn small-btn dg-add"
          onClick={() => {
            const first = t.columns.find((c) => !t.primaryKey.includes(c.name))?.name ?? t.columns[0]?.name;
            const cols = first ? [first] : [];
            edit(setIndexes(tables(), t.key, [...t.indexes, { name: newIndexName(t, cols, false), columns: cols, unique: false, kind: null }]));
          }}
        >
          <PlusIcon size={13} /> Add index
        </button>
      </div>
    </aside>
  );
}

/**
 * A name field. While the typed name belongs to another table or column it isn't applied (the
 * design keeps the last free name) and the field is marked; leaving the field shows the name the
 * design has.
 */
function NameInput({
  className,
  value,
  label,
  taken,
  disabled,
  onRename,
}: {
  className: string;
  value: string;
  label: string;
  taken: string;
  disabled?: boolean;
  onRename: (name: string) => boolean;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  const invalid = draft !== null && draft !== value;
  return (
    <input
      className={invalid ? `${className} dg-name-taken` : className}
      value={draft ?? value}
      aria-label={label}
      aria-invalid={invalid || undefined}
      title={invalid ? taken : undefined}
      spellCheck={false}
      disabled={disabled}
      onChange={(e) => setDraft(onRename(e.target.value) ? null : e.target.value)}
      onBlur={() => setDraft(null)}
    />
  );
}

export function normAction(a: string) {
  const u = a.trim().toUpperCase();
  return FK_ACTIONS.includes(u) ? u : "NO ACTION";
}
