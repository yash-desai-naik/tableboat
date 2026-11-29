import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type RefObject } from "react";
import { TableIcon, ViewIcon } from "../../shell/Icons";
import { edgeFor, bounds, links } from "./edges";
import { cardHeight, cardWidth, columnY, type Point } from "./layout";
import type { DTable, View } from "./store";

/** What the toolbar can ask of the canvas. */
export interface CanvasApi {
  fit(): void;
  zoomBy(factor: number): void;
  centerOn(key: string): void;
  /** The middle of what's on screen, in diagram coordinates (where a new table goes). */
  center(): Point;
}

export type Status = "added" | "changed";

interface Props {
  tables: DTable[];
  positions: Map<string, Point>;
  initialView: View | null;
  onViewChange: (v: View) => void;
  selected: string | null;
  onSelect: (key: string | null) => void;
  onMove: (key: string, p: Point) => void;
  onOpen: (t: DTable) => void;
  matches: Set<string>;
  design: boolean;
  status?: Map<string, Status>;
  onLink?: (from: { key: string; column: string }, to: { key: string; column: string }) => void;
  apiRef: RefObject<CanvasApi | null>;
}

const MIN_K = 0.08;
const MAX_K = 2.5;
/** Below this zoom only table names are drawn (and lines meet the headers). */
const COMPACT_K = 0.42;

type Gesture =
  | { type: "pan"; x0: number; y0: number; view: View; moved: boolean }
  | { type: "card"; x0: number; y0: number; key: string; origin: Point; moved: boolean }
  | { type: "link"; key: string; column: string; moved: boolean };

function isTyping(target: EventTarget | null) {
  const el = target as HTMLElement | null;
  return !!el?.closest?.("input, textarea, select, [contenteditable='true'], .cm-editor");
}

/**
 * The diagram surface: table cards (HTML) over one SVG layer of relationship lines, in a
 * single transformed layer. Only cards and lines near the screen are rendered, and nothing
 * runs between gestures.
 */
export function Canvas(props: Props) {
  const { tables, positions, selected, matches, design, status, apiRef } = props;
  const box = useRef<HTMLDivElement>(null);
  const [size, setSize] = useState({ w: 0, h: 0 });
  const [view, setView] = useState<View>(props.initialView ?? { x: 40, y: 40, k: 1 });
  const viewRef = useRef(view);
  viewRef.current = view;
  const [drag, setDrag] = useState<{ key: string; p: Point } | null>(null);
  const [linking, setLinking] = useState<{ key: string; column: string; to: Point } | null>(null);
  const gesture = useRef<Gesture | null>(null);
  const frame = useRef<number | null>(null);
  const pending = useRef<(() => void) | null>(null);
  const space = useRef(false);
  const fitted = useRef(props.initialView !== null);

  const latest = useRef(props);
  latest.current = props;

  const changeView = useCallback((v: View) => {
    setView(v);
    latest.current.onViewChange(v);
  }, []);

  // Run at most one update per frame while a gesture is going on.
  const schedule = (fn: () => void) => {
    pending.current = fn;
    if (frame.current !== null) return;
    frame.current = requestAnimationFrame(() => {
      frame.current = null;
      const f = pending.current;
      pending.current = null;
      f?.();
    });
  };
  useEffect(() => () => {
    if (frame.current !== null) cancelAnimationFrame(frame.current);
  }, []);

  useLayoutEffect(() => {
    const el = box.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setSize({ w: el.clientWidth, h: el.clientHeight }));
    ro.observe(el);
    setSize({ w: el.clientWidth, h: el.clientHeight });
    return () => ro.disconnect();
  }, []);

  const fit = useCallback(() => {
    const el = box.current;
    if (!el) return;
    const { tables: ts, positions: ps } = latest.current;
    const b = bounds(ts, ps);
    const w = el.clientWidth || 800;
    const h = el.clientHeight || 600;
    const k = Math.min(1, Math.max(MIN_K, Math.min((w - 60) / (b.x2 - b.x1 || 1), (h - 60) / (b.y2 - b.y1 || 1))));
    changeView({ k, x: (w - (b.x2 - b.x1) * k) / 2 - b.x1 * k, y: Math.max(20, (h - (b.y2 - b.y1) * k) / 2) - b.y1 * k });
  }, [changeView]);

  // First show: fit everything once the size and positions are known.
  useEffect(() => {
    if (!fitted.current && size.w > 0 && positions.size > 0) {
      fitted.current = true;
      fit();
    }
  }, [size.w, positions.size, fit]);

  const zoomAt = useCallback(
    (factor: number, cx: number, cy: number) => {
      const v = viewRef.current;
      const k = Math.min(MAX_K, Math.max(MIN_K, v.k * factor));
      changeView({ k, x: cx - ((cx - v.x) * k) / v.k, y: cy - ((cy - v.y) * k) / v.k });
    },
    [changeView],
  );

  useEffect(() => {
    apiRef.current = {
      fit,
      zoomBy: (f) => {
        const el = box.current;
        zoomAt(f, (el?.clientWidth ?? 0) / 2, (el?.clientHeight ?? 0) / 2);
      },
      centerOn: (key) => {
        const el = box.current;
        const t = latest.current.tables.find((x) => x.key === key);
        const p = latest.current.positions.get(key);
        if (!el || !t || !p) return;
        const k = Math.max(viewRef.current.k, 0.7);
        changeView({
          k,
          x: el.clientWidth / 2 - (p.x + cardWidth(t) / 2) * k,
          y: el.clientHeight / 2 - (p.y + Math.min(cardHeight(t), el.clientHeight / k - 40) / 2) * k,
        });
      },
      center: () => {
        const el = box.current;
        const v = viewRef.current;
        return { x: ((el?.clientWidth ?? 600) / 2 - v.x) / v.k - 100, y: ((el?.clientHeight ?? 400) / 2 - v.y) / v.k - 60 };
      },
    };
  }, [apiRef, fit, zoomAt, changeView]);

  // Wheel: scroll pans, Ctrl+wheel zooms at the pointer. Not passive, so the WebView doesn't zoom the page.
  useEffect(() => {
    const el = box.current;
    if (!el) return;
    const onWheel = (e: WheelEvent) => {
      if (isTyping(e.target) && !e.ctrlKey) return;
      if ((e.target as HTMLElement).closest(".dg-zoom")) return;
      e.preventDefault();
      const r = el.getBoundingClientRect();
      if (e.ctrlKey || e.metaKey) {
        zoomAt(Math.exp(-e.deltaY * (e.deltaMode === 1 ? 0.05 : 0.0018)), e.clientX - r.left, e.clientY - r.top);
      } else {
        const v = viewRef.current;
        const line = e.deltaMode === 1 ? 16 : 1;
        const dx = (e.shiftKey && !e.deltaX ? e.deltaY : e.deltaX) * line;
        const dy = (e.shiftKey && !e.deltaX ? 0 : e.deltaY) * line;
        changeView({ ...v, x: v.x - dx, y: v.y - dy });
      }
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, [zoomAt, changeView]);

  // Space held: drag anywhere to pan.
  useEffect(() => {
    const down = (e: KeyboardEvent) => {
      if (e.code === "Space" && !isTyping(e.target) && box.current?.isConnected) {
        space.current = true;
        box.current.classList.add("panning");
        if ((e.target as HTMLElement) === document.body || box.current.contains(e.target as Node)) e.preventDefault();
      }
    };
    const up = (e: KeyboardEvent) => {
      if (e.code === "Space") {
        space.current = false;
        box.current?.classList.remove("panning");
      }
    };
    window.addEventListener("keydown", down);
    window.addEventListener("keyup", up);
    return () => {
      window.removeEventListener("keydown", down);
      window.removeEventListener("keyup", up);
    };
  }, []);

  const toWorld = (clientX: number, clientY: number): Point => {
    const r = box.current!.getBoundingClientRect();
    const v = viewRef.current;
    return { x: (clientX - r.left - v.x) / v.k, y: (clientY - r.top - v.y) / v.k };
  };

  const onPointerDown = (e: React.PointerEvent) => {
    if (e.button !== 0 && e.button !== 1) return;
    const target = e.target as HTMLElement;
    if (isTyping(target) || target.closest(".dg-zoom")) return;
    const dot = target.closest<HTMLElement>(".dg-link-dot");
    const card = target.closest<HTMLElement>(".dg-card");
    const edge = target.closest<SVGElement>("[data-from]");
    if (space.current || e.button === 1 || (!card && !dot)) {
      if (edge && !space.current && e.button === 0) {
        // A click on a line selects the table that holds the key.
        gesture.current = null;
        props.onSelect(edge.getAttribute("data-from"));
        return;
      }
      gesture.current = { type: "pan", x0: e.clientX, y0: e.clientY, view: viewRef.current, moved: false };
    } else if (dot && design) {
      const key = dot.closest<HTMLElement>(".dg-card")!.dataset.key!;
      const column = dot.closest<HTMLElement>(".dg-col")!.dataset.col!;
      gesture.current = { type: "link", key, column, moved: false };
      setLinking({ key, column, to: toWorld(e.clientX, e.clientY) });
    } else if (card) {
      const key = card.dataset.key!;
      const origin = positions.get(key);
      if (!origin) return;
      gesture.current = { type: "card", x0: e.clientX, y0: e.clientY, key, origin, moved: false };
    }
    box.current!.setPointerCapture(e.pointerId);
    e.preventDefault();
    box.current!.focus({ preventScroll: true });
  };

  const onPointerMove = (e: React.PointerEvent) => {
    const g = gesture.current;
    if (!g) return;
    const { clientX, clientY } = e;
    if (g.type === "pan") {
      if (!g.moved && Math.abs(clientX - g.x0) + Math.abs(clientY - g.y0) < 3) return;
      g.moved = true;
      schedule(() => changeView({ ...g.view, x: g.view.x + clientX - g.x0, y: g.view.y + clientY - g.y0 }));
    } else if (g.type === "card") {
      if (!g.moved && Math.abs(clientX - g.x0) + Math.abs(clientY - g.y0) < 3) return;
      g.moved = true;
      const k = viewRef.current.k;
      schedule(() => setDrag({ key: g.key, p: { x: g.origin.x + (clientX - g.x0) / k, y: g.origin.y + (clientY - g.y0) / k } }));
    } else {
      g.moved = true;
      schedule(() => setLinking((l) => (l ? { ...l, to: toWorld(clientX, clientY) } : l)));
    }
  };

  const onPointerUp = (e: React.PointerEvent) => {
    const g = gesture.current;
    gesture.current = null;
    if (!g) return;
    if (frame.current !== null) {
      cancelAnimationFrame(frame.current);
      frame.current = null;
      pending.current = null;
    }
    if (g.type === "pan") {
      if (g.moved) changeView({ ...g.view, x: g.view.x + e.clientX - g.x0, y: g.view.y + e.clientY - g.y0 });
      else props.onSelect(null);
    } else if (g.type === "card") {
      if (g.moved) {
        const k = viewRef.current.k;
        props.onMove(g.key, { x: g.origin.x + (e.clientX - g.x0) / k, y: g.origin.y + (e.clientY - g.y0) / k });
      } else {
        props.onSelect(g.key);
      }
      setDrag(null);
    } else {
      setLinking(null);
      const hit = document.elementFromPoint(e.clientX, e.clientY)?.closest<HTMLElement>(".dg-col");
      const key = hit?.closest<HTMLElement>(".dg-card")?.dataset.key;
      const column = hit?.dataset.col;
      if (key && column && !(key === g.key && column === g.column)) props.onLink?.({ key: g.key, column: g.column }, { key, column });
    }
  };

  // ---------- what to draw ----------

  const allLinks = useMemo(() => links(tables), [tables]);
  const compact = view.k < COMPACT_K;
  const shown = useMemo(() => {
    if (!drag) return positions;
    const m = new Map(positions);
    m.set(drag.key, drag.p);
    return m;
  }, [positions, drag]);

  const related = useMemo(() => {
    if (!selected) return null;
    const s = new Set([selected]);
    for (const l of allLinks) {
      if (l.from.key === selected) s.add(l.to.key);
      if (l.to.key === selected) s.add(l.from.key);
    }
    return s;
  }, [selected, allLinks]);

  const margin = 200 / view.k;
  const vx1 = -view.x / view.k - margin;
  const vy1 = -view.y / view.k - margin;
  const vx2 = (size.w - view.x) / view.k + margin;
  const vy2 = (size.h - view.y) / view.k + margin;

  const cards = tables.filter((t) => {
    const p = shown.get(t.key);
    return p && p.x < vx2 && p.y < vy2 && p.x + cardWidth(t) > vx1 && p.y + cardHeight(t, compact) > vy1;
  });
  const edges = allLinks
    .map((l) => edgeFor(l, shown, compact))
    .filter((e): e is NonNullable<typeof e> => !!e && e.box.x1 < vx2 && e.box.y1 < vy2 && e.box.x2 > vx1 && e.box.y2 > vy1);

  let linkLine: string | null = null;
  if (linking) {
    const t = tables.find((x) => x.key === linking.key);
    const p = shown.get(linking.key);
    if (t && p) {
      const ax = p.x + cardWidth(t);
      const ay = p.y + columnY(t, linking.column, compact);
      linkLine = `M${ax},${ay} L${linking.to.x},${linking.to.y}`;
    }
  }

  const grid = 24 * view.k;
  return (
    <div
      ref={box}
      className="dg-canvas"
      tabIndex={-1}
      style={{
        backgroundSize: `${grid}px ${grid}px`,
        backgroundPosition: `${view.x}px ${view.y}px`,
      }}
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={onPointerUp}
      onPointerCancel={onPointerUp}
      onDoubleClick={(e) => {
        // Pointer capture can retarget the event to the canvas: look at what's under the pointer.
        const under = document.elementFromPoint(e.clientX, e.clientY) as HTMLElement | null;
        const key = under?.closest<HTMLElement>(".dg-card")?.dataset.key;
        const t = key ? tables.find((x) => x.key === key) : undefined;
        if (t) props.onOpen(t);
      }}
    >
      <div className="dg-world" style={{ transform: `translate(${view.x}px, ${view.y}px) scale(${view.k})` }}>
        <svg className="dg-lines" width="1" height="1" aria-hidden="true">
          {edges.map((e) => {
            const hl = related && (e.from === selected || e.to === selected);
            const cls = hl ? "dg-edge hl" : related ? "dg-edge dim" : "dg-edge";
            return (
              <g key={e.id} className={cls} data-from={e.from}>
                <title>{e.label}</title>
                <path className="dg-edge-hit" d={e.d} />
                <path className="dg-edge-line" d={e.d} />
                <path className="dg-edge-mark" d={e.marks} />
              </g>
            );
          })}
          {linkLine && <path className="dg-link-line" d={linkLine} />}
        </svg>
        {cards.map((t) => {
          const p = shown.get(t.key)!;
          return (
            <Card
              key={t.key}
              table={t}
              x={p.x}
              y={p.y}
              compact={compact}
              selected={t.key === selected}
              dim={!!related && !related.has(t.key)}
              match={matches.has(t.key)}
              design={design}
              status={status?.get(t.key) ?? null}
              dragging={drag?.key === t.key}
            />
          );
        })}
      </div>
      <div className="dg-zoom">
        <button className="icon-btn small" title="Zoom out (Ctrl+wheel)" onClick={() => apiRef.current?.zoomBy(1 / 1.25)}>
          −
        </button>
        <button className="link-btn dg-zoom-pct" title="Reset to 100 %" onClick={() => apiRef.current?.zoomBy(1 / view.k)}>
          {Math.round(view.k * 100)}%
        </button>
        <button className="icon-btn small" title="Zoom in (Ctrl+wheel)" onClick={() => apiRef.current?.zoomBy(1.25)}>
          +
        </button>
        <button className="btn small-btn" title="Fit the whole diagram on screen" onClick={() => apiRef.current?.fit()}>
          Fit
        </button>
      </div>
    </div>
  );
}

interface CardProps {
  table: DTable;
  x: number;
  y: number;
  compact: boolean;
  selected: boolean;
  dim: boolean;
  match: boolean;
  design: boolean;
  status: Status | null;
  dragging: boolean;
}

const Card = memo(function Card({ table: t, x, y, compact, selected, dim, match, design, status, dragging }: CardProps) {
  const fkCols = new Set(t.foreignKeys.flatMap((f) => f.columns));
  const cls = [
    "dg-card",
    t.kind === "view" ? "view" : "",
    selected ? "sel" : "",
    dim ? "dim" : "",
    match ? "match" : "",
    status ?? "",
    dragging ? "dragging" : "",
  ].join(" ");
  return (
    <div className={cls} data-key={t.key} style={{ left: x, top: y, width: cardWidth(t) }}>
      <div className="dg-card-head" title={t.comment ? `${t.name} – ${t.comment}` : t.name}>
        <span className="dg-card-icon">{t.kind === "view" ? <ViewIcon size={13} /> : <TableIcon size={13} />}</span>
        <span className="dg-card-name">{t.name}</span>
      </div>
      {!compact &&
        t.columns.map((c, i) => {
          const pk = t.primaryKey.includes(c.name);
          const fk = fkCols.has(c.name);
          return (
            <div
              key={i}
              className={`dg-col${c.original === null && design && t.original !== null ? " added" : ""}`}
              data-col={c.name}
              title={`${c.name} ${c.typeName}${c.nullable ? "" : " NOT NULL"}${c.default ? ` DEFAULT ${c.default}` : ""}${c.autoIncrement ? " (auto increment)" : ""}${c.comment ? ` – ${c.comment}` : ""}`}
            >
              <span className={pk ? "dg-key pk" : fk ? "dg-key fk" : "dg-key"}>{pk ? "PK" : fk ? "FK" : ""}</span>
              <span className={c.nullable ? "dg-col-name" : "dg-col-name nn"}>{c.name}</span>
              <span className="dg-col-type">{c.typeName}</span>
              {design && t.kind === "table" && <span className="dg-link-dot" title="Drag onto a column of another table to add a foreign key" />}
            </div>
          );
        })}
      {!compact && t.columns.length === 0 && <div className="dg-col empty">No columns</div>}
    </div>
  );
});
