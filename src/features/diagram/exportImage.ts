import { bounds, edgeFor, links } from "./edges";
import { cardHeight, cardWidth, HEADER_H, ROW_H, type Point } from "./layout";
import type { DTable } from "./store";

/**
 * A standalone SVG of the whole diagram (every table, not just what's on screen), drawn with
 * the current theme's colours resolved to plain values. No foreignObject, so it opens anywhere
 * and can be turned into a PNG.
 */

function esc(s: string) {
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
}

/** Cut text to roughly fit a width (the same estimate the cards use). */
function fit(s: string, width: number, charW = 6.6) {
  const max = Math.max(3, Math.floor(width / charW));
  return s.length > max ? `${s.slice(0, max - 1)}…` : s;
}

export function diagramSvg(tables: DTable[], positions: Map<string, Point>, from: HTMLElement): { svg: string; width: number; height: number } {
  const css = getComputedStyle(from);
  const v = (name: string, fallback: string) => css.getPropertyValue(name).trim() || fallback;
  const c = {
    bg: v("--bg", "#ffffff"),
    card: v("--surface-raised", "#ffffff"),
    head: v("--bg-chrome", "#f4f4f4"),
    border: v("--border-strong", "#cccccc"),
    text: v("--text", "#222222"),
    muted: v("--text-3", "#888888"),
    line: v("--text-3", "#888888"),
    pk: v("--warning", "#b7791f"),
    fk: v("--accent", "#c2410c"),
    table: v("--kind-table", "#2563eb"),
    view: v("--kind-view", "#7c3aed"),
  };
  const font = v("--font-ui", "system-ui, sans-serif").replace(/"/g, "'");
  const mono = v("--font-mono", "monospace").replace(/"/g, "'");

  const pad = 30;
  const b = bounds(tables, positions);
  const width = Math.ceil(b.x2 - b.x1 + pad * 2);
  const height = Math.ceil(b.y2 - b.y1 + pad * 2);
  const ox = pad - b.x1;
  const oy = pad - b.y1;

  const out: string[] = [];
  out.push(
    `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}" viewBox="0 0 ${width} ${height}" font-family="${esc(font)}" font-size="12">`,
    `<rect width="100%" height="100%" fill="${c.bg}"/>`,
    `<g transform="translate(${ox} ${oy})">`,
    `<g fill="none" stroke="${c.line}" stroke-width="1.3">`,
  );
  for (const l of links(tables)) {
    const e = edgeFor(l, positions, false);
    if (e) out.push(`<path d="${e.d}"/><path d="${e.marks}"/>`);
  }
  out.push(`</g>`);

  for (const t of tables) {
    const p = positions.get(t.key);
    if (!p) continue;
    const w = cardWidth(t);
    const h = cardHeight(t);
    const fkCols = new Set(t.foreignKeys.flatMap((f) => f.columns));
    out.push(
      `<g transform="translate(${p.x} ${p.y})">`,
      `<rect x="0.5" y="0.5" width="${w - 1}" height="${h - 1}" rx="6" fill="${c.card}" stroke="${c.border}"/>`,
      `<path d="M0.5 ${HEADER_H} H${w - 0.5}" stroke="${c.border}"/>`,
      `<rect x="0.5" y="0.5" width="${w - 1}" height="3" rx="1.5" fill="${t.kind === "view" ? c.view : c.table}"/>`,
      `<text x="10" y="${HEADER_H / 2 + 5}" font-weight="600" fill="${c.text}">${esc(fit(t.name, w - 20, 7.2))}</text>`,
    );
    t.columns.forEach((col, i) => {
      const y = HEADER_H + i * ROW_H + ROW_H / 2 + 4;
      const pk = t.primaryKey.includes(col.name);
      const fk = fkCols.has(col.name);
      if (pk || fk) out.push(`<text x="8" y="${y}" font-size="9" font-weight="700" fill="${pk ? c.pk : c.fk}">${pk ? "PK" : "FK"}</text>`);
      const typeW = Math.min(w * 0.45, col.typeName.length * 6 + 4);
      out.push(
        `<text x="30" y="${y}" fill="${c.text}"${col.nullable ? "" : ' font-weight="600"'}>${esc(fit(col.name, w - 44 - typeW))}</text>`,
        `<text x="${w - 10}" y="${y}" text-anchor="end" font-family="${esc(mono)}" font-size="11" fill="${c.muted}">${esc(fit(col.typeName, typeW, 6))}</text>`,
      );
    });
    out.push(`</g>`);
  }
  out.push(`</g></svg>`);
  return { svg: out.join("\n"), width, height };
}

/** Render the SVG to a PNG (base64, without the data: prefix). Large diagrams are scaled down to stay within memory. */
export async function svgToPngBase64(svg: string, width: number, height: number): Promise<string> {
  const maxPixels = 24_000_000;
  const maxSide = 16_000;
  let scale = 2;
  scale = Math.min(scale, Math.sqrt(maxPixels / (width * height)), maxSide / width, maxSide / height);
  const w = Math.max(1, Math.floor(width * scale));
  const h = Math.max(1, Math.floor(height * scale));
  const img = new Image();
  img.decoding = "async";
  const url = URL.createObjectURL(new Blob([svg], { type: "image/svg+xml" }));
  try {
    await new Promise<void>((resolve, reject) => {
      img.onload = () => resolve();
      img.onerror = () => reject(new Error("Could not draw the diagram."));
      img.src = url;
    });
    const canvas = document.createElement("canvas");
    canvas.width = w;
    canvas.height = h;
    const ctx = canvas.getContext("2d");
    if (!ctx) throw new Error("Could not draw the diagram.");
    ctx.drawImage(img, 0, 0, w, h);
    const data = canvas.toDataURL("image/png");
    canvas.width = 0;
    canvas.height = 0;
    return data.slice(data.indexOf(",") + 1);
  } finally {
    URL.revokeObjectURL(url);
  }
}
