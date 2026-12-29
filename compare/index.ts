// two indexes over the same logs, table by table: bun compare/index.ts <a.sqlite> <b.sqlite>
// prints counts only. Fine for private data
import { Database } from "bun:sqlite"

const TABLES: Record<string, { key: string; columns: string; where?: string }> = {
  sessions: { key: "session_id", columns: "source session_index date ts updated_ts title directory agent parent_id turn_count preview" },
  turns: { key: "session_id seq", columns: "id source session_index msg_seq msg_id ts date role kind tool call_id content model" },
  flagged: { key: "session_id from_seq", columns: "to_seq" },
  watermarks: { key: "session_id", columns: "msg_seq" },
  file_watermarks: { key: "session_id", columns: "path offset" },
  history_sessions: { key: "session_id", columns: "" },
  meta: { key: "key", columns: "value", where: "x.key != 'last_sync_ms'" },
}

/** every table and column with its number of differences and rows. `slack` ms: how far the times of memories may be
 *  apart, a deleted one gets the time of the sync that noticed */
export function compare(a: string, b: string, slack = 0): { what: string; diff: number; more: string }[] {
  const db = new Database(":memory:")
  for (const [name, path] of [["a", a], ["b", b]]) db.query(`ATTACH ? AS ${name}`).run(path!)
  db.exec("PRAGMA query_only = 1; PRAGMA mmap_size = 2147418112")
  const num = (sql: string) => Object.values(db.query(sql).get() as object)[0] as number
  const out: { what: string; diff: number; more: string }[] = []
  for (const [t, { key, columns, where = "1" }] of Object.entries(TABLES)) {
    const on = key.split(" ").map((k) => `x.${k} = y.${k}`).join(" AND ")
    const only = (p: string, q: string) => num(`SELECT COUNT(*) FROM ${p}.${t} x WHERE ${where} AND NOT EXISTS (SELECT 1 FROM ${q}.${t} y WHERE ${on})`)
    out.push({ what: `${t}: rows`, diff: only("a", "b") + only("b", "a"), more: `(${num(`SELECT COUNT(*) FROM a.${t}`)} / ${num(`SELECT COUNT(*) FROM b.${t}`)})` })
    const cols = columns.split(" ").filter(Boolean)
    if (!cols.length) continue
    const same = (c: string) => (slack && /ts$/.test(c) ? `AND NOT (x.source = 'claude-memory' AND ABS(x.${c} - y.${c}) <= ${slack})` : "")
    const sums = cols.map((c) => `SUM((x.${c} IS NOT y.${c} OR typeof(x.${c}) != typeof(y.${c})) ${same(c)}) AS ${c}`).join(", ")
    const row = db.query(`SELECT ${sums} FROM a.${t} x JOIN b.${t} y ON ${on} WHERE ${where}`).get() as Record<string, number>
    for (const c of cols) if (row[c]) out.push({ what: `${t}.${c}`, diff: row[c]!, more: "" })
  }
  // the full-text index, through what it answers
  for (const q of ["the", "error OR fail*", '"no such file"', "nix NOT rust"]) {
    const sum = (d: string) => num(`SELECT COUNT(*) || ' ' || TOTAL(rowid) FROM ${d}.turns_fts WHERE turns_fts MATCH '${q}'`)
    out.push({ what: `fts ${q}`, diff: Number(sum("a") !== sum("b")), more: "" })
  }
  db.close()
  return out
}

if (import.meta.main) {
  const all = compare(process.argv[2]!, process.argv[3]!)
  for (const { what, diff, more } of all) console.log(`${diff ? "DIFF" : "same"} ${what}${diff ? `: ${diff}` : ""} ${more}`.trimEnd())
  process.exit(all.some((r) => r.diff) ? 1 : 0)
}
