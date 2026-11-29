import type { Table } from "./api";

/**
 * Card geometry is pure arithmetic (fixed header and row heights, width from text length), so
 * relationship lines can be anchored on exact column rows without measuring the DOM.
 */

export const HEADER_H = 30;
export const ROW_H = 22;
export const PAD_B = 6;
const CHAR_W = 6.8;

export interface Point {
  x: number;
  y: number;
}

export function cardWidth(t: Table): number {
  let longest = t.name.length * 1.1 + 4;
  for (const c of t.columns) longest = Math.max(longest, c.name.length + c.typeName.length + 4);
  return Math.round(Math.min(340, Math.max(170, longest * CHAR_W + 44)));
}

export function cardHeight(t: Table, compact = false): number {
  return compact ? HEADER_H : HEADER_H + Math.max(1, t.columns.length) * ROW_H + PAD_B;
}

/** Middle of a column's row (or of the header when columns aren't shown). */
export function columnY(t: Table, column: string, compact: boolean): number {
  if (compact) return HEADER_H / 2;
  const i = t.columns.findIndex((c) => c.name === column);
  return i < 0 ? HEADER_H / 2 : HEADER_H + i * ROW_H + ROW_H / 2;
}

const GAP_X = 90;
const GAP_Y = 36;

/**
 * A first layout: tables linked by foreign keys form groups; inside a group, referenced
 * (parent) tables sit left of the tables that point at them, in layers. Groups are packed
 * in rows, largest first, and unrelated tables fill a grid at the end.
 */
export function autoLayout(tables: { key: string; table: Table }[]): Map<string, Point> {
  const byName = new Map<string, string>();
  for (const { key, table } of tables) byName.set(table.name.toLowerCase(), key);
  const info = new Map(tables.map(({ key, table }) => [key, { w: cardWidth(table), h: cardHeight(table) }]));

  // parent (referenced) → children (holding the key), and undirected neighbours.
  const parents = new Map<string, Set<string>>();
  const neighbours = new Map<string, Set<string>>();
  for (const { key } of tables) {
    parents.set(key, new Set());
    neighbours.set(key, new Set());
  }
  for (const { key, table } of tables) {
    for (const fk of table.foreignKeys) {
      const target = byName.get(fk.refTable.toLowerCase());
      if (!target || target === key) continue;
      parents.get(key)!.add(target);
      neighbours.get(key)!.add(target);
      neighbours.get(target)!.add(key);
    }
  }

  // Connected groups.
  const seen = new Set<string>();
  const groups: string[][] = [];
  const singles: string[] = [];
  for (const { key } of tables) {
    if (seen.has(key)) continue;
    const group: string[] = [];
    const stack = [key];
    seen.add(key);
    while (stack.length) {
      const k = stack.pop()!;
      group.push(k);
      for (const n of neighbours.get(k)!) {
        if (!seen.has(n)) {
          seen.add(n);
          stack.push(n);
        }
      }
    }
    if (group.length === 1) singles.push(key);
    else groups.push(group);
  }
  groups.sort((a, b) => b.length - a.length);

  const placed = new Map<string, Point>();
  const blocks: { w: number; h: number; place: (x: number, y: number) => void }[] = [];

  for (const group of groups) {
    // Layer = longest chain of parents (cycles are cut by the iteration limit).
    const layer = new Map<string, number>(group.map((k) => [k, 0]));
    for (let pass = 0; pass < group.length; pass++) {
      let changed = false;
      for (const k of group) {
        for (const p of parents.get(k)!) {
          const want = (layer.get(p) ?? 0) + 1;
          if (want > layer.get(k)! && want < group.length) {
            layer.set(k, want);
            changed = true;
          }
        }
      }
      if (!changed) break;
    }
    const layers: string[][] = [];
    for (const k of group) (layers[layer.get(k)!] ??= []).push(k);
    const compacted = layers.filter((l) => l && l.length);
    // Order each layer by the average position of its parents, so lines cross less.
    const order = new Map<string, number>();
    compacted.forEach((l, li) => {
      if (li > 0) {
        const score = (k: string) => {
          const ps = [...parents.get(k)!].filter((p) => order.has(p));
          return ps.length ? ps.reduce((s, p) => s + order.get(p)!, 0) / ps.length : Number.MAX_SAFE_INTEGER;
        };
        l.sort((a, b) => score(a) - score(b));
      }
      l.forEach((k, i) => order.set(k, i));
    });
    // Tall layers wrap into several columns so a group never becomes a single tower.
    const maxH = Math.max(900, Math.sqrt(group.reduce((s, k) => s + info.get(k)!.w * info.get(k)!.h, 0)) * 1.2);
    const local = new Map<string, Point>();
    let x = 0;
    let height = 0;
    for (const l of compacted) {
      let y = 0;
      let colW = 0;
      for (const k of l) {
        const { w, h } = info.get(k)!;
        if (y > 0 && y + h > maxH) {
          x += colW + GAP_X / 2;
          y = 0;
          colW = 0;
        }
        local.set(k, { x, y });
        y += h + GAP_Y;
        colW = Math.max(colW, w);
        height = Math.max(height, y);
      }
      x += colW + GAP_X;
    }
    blocks.push({
      w: x - GAP_X,
      h: height - GAP_Y,
      place: (ox, oy) => {
        for (const [k, p] of local) placed.set(k, { x: ox + p.x, y: oy + p.y });
      },
    });
  }

  // Unrelated tables: a grid of fixed-width cells.
  if (singles.length) {
    singles.sort((a, b) => a.localeCompare(b));
    const cellW = Math.max(...singles.map((k) => info.get(k)!.w)) + GAP_X / 2;
    const cols = Math.max(1, Math.round(Math.sqrt(singles.length * 1.6)));
    const local = new Map<string, Point>();
    let rowY = 0;
    let rowH = 0;
    singles.forEach((k, i) => {
      if (i > 0 && i % cols === 0) {
        rowY += rowH + GAP_Y;
        rowH = 0;
      }
      local.set(k, { x: (i % cols) * cellW, y: rowY });
      rowH = Math.max(rowH, info.get(k)!.h);
    });
    blocks.push({
      w: Math.min(cols, singles.length) * cellW,
      h: rowY + rowH,
      place: (ox, oy) => {
        for (const [k, p] of local) placed.set(k, { x: ox + p.x, y: oy + p.y });
      },
    });
  }

  // Pack the blocks in rows about as wide as the whole diagram is tall.
  const area = blocks.reduce((s, b) => s + (b.w + GAP_X) * (b.h + GAP_X), 0);
  const rowLimit = Math.max(1200, Math.sqrt(area) * 1.5);
  let x = 0;
  let y = 0;
  let rowH = 0;
  for (const b of blocks) {
    if (x > 0 && x + b.w > rowLimit) {
      x = 0;
      y += rowH + GAP_X;
      rowH = 0;
    }
    b.place(x, y);
    x += b.w + GAP_X * 1.5;
    rowH = Math.max(rowH, b.h);
  }
  return placed;
}

/** A spot right of everything, for a table that has no saved position. */
export function freeSpot(positions: Iterable<Point>, near?: Point): Point {
  if (near) return near;
  let maxX = 0;
  let any = false;
  for (const p of positions) {
    any = true;
    maxX = Math.max(maxX, p.x);
  }
  return { x: any ? maxX + 380 : 0, y: 0 };
}
