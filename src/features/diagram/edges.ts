import { cardHeight, cardWidth, columnY, type Point } from "./layout";
import type { DTable } from "./store";

/** A relationship line between the exact columns of a foreign key, with its end markers. */
export interface Edge {
  id: string;
  from: string;
  to: string;
  /** The line. */
  d: string;
  /** Crow's foot at the key's side ("many"), a bar at the referenced side ("one"). */
  marks: string;
  /** Bounding box, for skipping lines that are off screen. */
  box: { x1: number; y1: number; x2: number; y2: number };
  label: string;
}

/** Which tables each foreign key links (computed once per table list). */
export interface Link {
  id: string;
  from: DTable;
  to: DTable;
  column: string;
  refColumn: string;
  label: string;
}

export function links(tables: DTable[]): Link[] {
  const byName = new Map(tables.map((t) => [t.name.toLowerCase(), t]));
  const out: Link[] = [];
  for (const t of tables) {
    t.foreignKeys.forEach((fk, i) => {
      const target = byName.get(fk.refTable.toLowerCase());
      if (!target) return;
      out.push({
        id: `${t.key}#${i}`,
        from: t,
        to: target,
        column: fk.columns[0] ?? "",
        refColumn: fk.refColumns[0] ?? "",
        label: `${t.name}(${fk.columns.join(", ")}) → ${fk.refTable}(${fk.refColumns.join(", ")})`,
      });
    });
  }
  return out;
}

export function edgeFor(link: Link, positions: Map<string, Point>, compact: boolean): Edge | null {
  const a = positions.get(link.from.key);
  const b = positions.get(link.to.key);
  if (!a || !b) return null;
  const aw = cardWidth(link.from);
  const bw = cardWidth(link.to);
  const ay = a.y + columnY(link.from, link.column, compact);
  const by = b.y + columnY(link.to, link.refColumn, compact);
  const self = link.from.key === link.to.key;

  // Leave from the side facing the other card; loop out on the right for a key to the same table
  // (or when the cards overlap horizontally).
  let sa: 1 | -1;
  let sb: 1 | -1;
  if (self) {
    sa = 1;
    sb = 1;
  } else if (a.x + aw + 24 < b.x) {
    sa = 1;
    sb = -1;
  } else if (b.x + bw + 24 < a.x) {
    sa = -1;
    sb = 1;
  } else {
    sa = 1;
    sb = 1;
  }
  const ax = sa === 1 ? a.x + aw : a.x;
  const bx = sb === 1 ? b.x + bw : b.x;
  const reach = sa === sb ? Math.max(40, Math.abs(ax - bx) / 2 + 40) : Math.max(36, Math.abs(bx - ax) / 2);
  const d = `M${ax},${ay} C${ax + sa * reach},${ay} ${bx + sb * reach},${by} ${bx},${by}`;

  // Crow's foot at the key's end, bar at the referenced end.
  const f = 11;
  const marks =
    `M${ax + sa * f},${ay} L${ax},${ay - 6} M${ax + sa * f},${ay} L${ax},${ay + 6} M${ax + sa * f},${ay} L${ax},${ay} ` +
    `M${bx + sb * 8},${by - 6} L${bx + sb * 8},${by + 6}`;
  const xs = [ax, bx, ax + sa * reach, bx + sb * reach];
  const box = { x1: Math.min(...xs), y1: Math.min(ay, by) - 8, x2: Math.max(...xs), y2: Math.max(ay, by) + 8 };
  return { id: link.id, from: link.from.key, to: link.to.key, d, marks, box, label: link.label };
}

/** The whole diagram's extent. */
export function bounds(tables: DTable[], positions: Map<string, Point>, compact = false) {
  let x1 = Infinity;
  let y1 = Infinity;
  let x2 = -Infinity;
  let y2 = -Infinity;
  for (const t of tables) {
    const p = positions.get(t.key);
    if (!p) continue;
    x1 = Math.min(x1, p.x);
    y1 = Math.min(y1, p.y);
    x2 = Math.max(x2, p.x + cardWidth(t));
    y2 = Math.max(y2, p.y + cardHeight(t, compact));
  }
  if (!Number.isFinite(x1)) return { x1: 0, y1: 0, x2: 400, y2: 300 };
  return { x1, y1, x2, y2 };
}
