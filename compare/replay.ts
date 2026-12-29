// the same tool calls on both versions: bun compare/replay.ts <index.sqlite> <calls.jsonl> [ts checkout]
// calls: one {"tool", "input", "session"} per line. Prints times and how many answers differ, no contents
import { join } from "node:path"

const [index, file, checkout = join(process.env.HOME!, "projects/opencode-tardigrade")] = process.argv.slice(2)
const { DEFAULT_POLICY, TOOL_SPECS } = await import(join(checkout, "src/tools.ts"))
const lines = [...new Set((await Bun.file(file!).text()).split("\n").filter(Boolean))]

const rust = Bun.spawnSync([process.env.TARDIGRADE_RS ?? join(import.meta.dir, "../target/release/tardigrade"), "replay"], {
  stdin: Buffer.from(lines.join("\n")),
  env: { ...process.env, TARDIGRADE_INDEX_DB: index! },
  stderr: "inherit",
})
const theirs = rust.stdout.toString().trim().split("\n").map((l) => JSON.parse(l))

const rows = lines.map((line, i) => {
  const { tool, input, session } = JSON.parse(line)
  const spec = TOOL_SPECS.find((s: any) => s.name === tool)!
  let ms = Infinity
  let out: any
  for (let n = 0; n < (process.env.RUNS ? Number(process.env.RUNS) : 3); n++) {
    const start = performance.now()
    try {
      out = { out: JSON.stringify(spec.run(index, DEFAULT_POLICY, input, { sessionId: session ?? null })) }
    } catch (e) {
      out = { error: (e as Error).message }
    }
    ms = Math.min(ms, performance.now() - start)
  }
  const r = theirs[i]
  return { i, tool, ts: ms, rust: r.ms as number, same: r.out === out.out && r.error === out.error, failed: !!out.error }
})

const at = (xs: number[], p: number) => [...xs].sort((a, b) => a - b)[Math.min(xs.length - 1, Math.floor(xs.length * p))]!.toFixed(2).padStart(8)
for (const tool of new Set(rows.map((r) => r.tool))) {
  const all = rows.filter((r) => r.tool === tool)
  for (const v of ["ts", "rust"] as const) {
    const ms = all.map((r) => r[v])
    console.log(tool.padEnd(16), v.padEnd(5), `n ${all.length}  p50${at(ms, 0.5)}  p90${at(ms, 0.9)}  p95${at(ms, 0.95)}  max${at(ms, 1)}  sum ${ms.reduce((a, b) => a + b, 0).toFixed(0)} ms`)
  }
}
const diff = rows.filter((r) => !r.same)
console.log(`answers: ${rows.length - diff.length} the same (${rows.filter((r) => r.failed).length} of them errors), ${diff.length} different`, diff.length ? `lines ${diff.map((r) => r.i).slice(0, 40)}` : "")
if (process.env.OUT) await Bun.write(process.env.OUT, rows.map((r) => JSON.stringify({ ...r, line: lines[r.i] })).join("\n"))
