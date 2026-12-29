// Draws the charts in the README from what compare/bench.ts measured: bun compare/charts.ts [docs/bench.json]
// One file per chart and color scheme, docs/<chart>-<light|dark>.svg
import { join } from "node:path"

const docs = join(import.meta.dir, "../docs")
type Pair = { ts: number; rust: number }
const bench = (await Bun.file(process.argv[2] ?? join(docs, "bench.json")).json()) as {
  turns: number; sessions: number; rounds: number; medians: Record<string, Pair>; real_calls: Record<string, { ts: number[]; rust: number[] }>
}

const THEMES = {
  light: { ink: "#191919", soft: "#59636e", axis: "#c2c2c2", grid: "#e7e7e7", ts: "#257de0", rust: "#f47230", page: "#ffffff" },
  dark: { ink: "#efefef", soft: "#9c9c9c", axis: "#474747", grid: "#262b32", ts: "#338ced", rust: "#e76624", page: "#0d1117" },
}
type Theme = (typeof THEMES)["light"]
const NAMES = { ts: "TypeScript (original)", rust: "Rust" }
const WIDTH = 760

const esc = (s: string) => s.replaceAll("&", "&amp;").replaceAll("<", "&lt;")
const num = (n: number) => (n >= 100 ? n.toFixed(0) : n.toFixed(1))
const times = (p: Pair) => (p.ts / p.rust >= 9.95 ? (p.ts / p.rust).toFixed(0) : (p.ts / p.rust).toFixed(1)) + "x"
const quantile = (list: number[], p: number) => list.toSorted((a, b) => a - b)[Math.min(list.length - 1, Math.floor(list.length * p))]!

function text(x: number, y: number, s: string, fill: string, more = "") {
  return `<text x="${x}" y="${y}" fill="${fill}"${more && ` ${more}`}>${esc(s)}</text>`
}
/** square at the baseline, round at the end that carries the value */
function bar(x: number, y: number, w: number, h: number, fill: string) {
  const r = Math.min(4, w / 2)
  return `<path d="M${x} ${y}h${(w - r).toFixed(1)}a${r} ${r} 0 0 1 ${r} ${r}v${h - 2 * r}a${r} ${r} 0 0 1 -${r} ${r}h-${(w - r).toFixed(1)}z" fill="${fill}"/>`
}
const legend = (t: Theme, y: number) =>
  `<rect x="0" y="${y - 10}" width="12" height="12" rx="3" fill="${t.ts}"/>${text(18, y, NAMES.ts, t.ink)}<rect x="176" y="${y - 10}" width="12" height="12" rx="3" fill="${t.rust}"/>${text(194, y, NAMES.rust, t.ink)}`

interface Panel { title: string; note: string; unit: string; rows: [name: string, value: Pair][] }

/** two bars per row, panels below each other. Every panel has a scale of its own, because its longest bar fills it */
function bars(t: Theme, panels: Panel[]) {
  const [left, right, height, pitch] = [236, 118, 13, 46]
  const out: string[] = [legend(t, 14)]
  let y = 50
  for (const { title, note, unit, rows } of panels) {
    out.push(text(0, y, title, t.ink, 'font-size="15" font-weight="600"'), text(0, y + 19, note, t.soft))
    out.push(text(WIDTH, y + 19, "faster", t.soft, 'text-anchor="end"'))
    y += 34
    const top = y
    const max = Math.max(...rows.map(([, v]) => v.ts))
    for (const [name, value] of rows) {
      const from = y + (pitch - 2 * height - 2) / 2
      out.push(text(left - 12, from + height + 5, name, t.ink, 'text-anchor="end"'))
      for (const [i, v] of (["ts", "rust"] as const).entries()) {
        const w = Math.max(2, (value[v] / max) * (WIDTH - left - right))
        out.push(bar(left, from + i * (height + 2), w, height, t[v]))
        out.push(text(left + Math.round(w) + 6, from + i * (height + 2) + 11, `${num(value[v])}${i ? "" : ` ${unit}`}`, t.ink, 'font-size="12"'))
      }
      out.push(text(WIDTH, from + height + 5, times(value), t.ink, 'text-anchor="end" font-weight="600"'))
      y += pitch
    }
    out.push(`<path d="M${left - 0.5} ${top}V${y}" stroke="${t.axis}"/>`)
    y += 38
  }
  return { height: y - 26, body: out.join("\n") }
}

const m = bench.medians
const thousand = (n: number) => `${Math.round(n / 1000)},000`
const real = (tool: string, p: number): Pair => ({ ts: quantile(bench.real_calls[tool]!.ts, p), rust: quantile(bench.real_calls[tool]!.rust, p) })
const seconds = (p: Pair): Pair => ({ ts: p.ts / 1000, rust: p.rust / 1000 })
const n = (tool: string) => bench.real_calls[tool]!.ts.length

const CHARTS: Record<string, { label: string; draw: (t: Theme) => { height: number; body: string } }> = {
  speed: {
    label: "Time per call and per job, TypeScript and Rust version",
    draw: (t) =>
      bars(t, [
        {
          title: "What an agent waits for",
          note: `ms through the MCP server, median. index of ${thousand(bench.turns)} turns`,
          unit: "ms",
          rows: ["server start", "first answer in a new session", "call, nothing new in the logs", "search", "search right after a transcript grew"].map((k) => [k.replace("right after a transcript grew", "after a transcript grew"), m[k]!]),
        },
        {
          title: "Calls agents really made, and a call after a shell command",
          note: `ms. ${n("sessions_search")} searches and ${n("sessions_query")} SQL queries taken from the logs and repeated`,
          unit: "ms",
          rows: [
            ["search, median", real("sessions_search", 0.5)],
            ["search, 90th percentile", real("sessions_search", 0.9)],
            ["SQL query, median", real("sessions_query", 0.5)],
            ["SQL query, 90th percentile", real("sessions_query", 0.9)],
            ["after a zsh command, median", m["call after a zsh command"]!],
          ],
        },
        { title: "Whole index from scratch", note: "seconds. mostly SQLite writing the full-text index, the same C code in both", unit: "s", rows: [["all logs", seconds(m["whole index from scratch"]!)]] },
      ]),
  },
}

for (const [name, { label, draw }] of Object.entries(CHARTS))
  for (const [scheme, theme] of Object.entries(THEMES)) {
    const { height, body } = draw(theme)
    const file = join(docs, `${name}-${scheme}.svg`)
    await Bun.write(
      file,
      `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${WIDTH} ${height}" width="${WIDTH}" height="${height}" role="img" aria-label="${esc(label)}" font-family="-apple-system, BlinkMacSystemFont, 'Segoe UI', 'Noto Sans', Helvetica, Arial, sans-serif" font-size="13">\n${body}\n</svg>\n`,
    )
    console.log(file)
  }
