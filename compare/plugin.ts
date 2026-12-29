// The opencode plugins of both versions: bun compare/plugin.ts <copy of an index> <calls.jsonl> [ts checkout]
//
// Loads them into a stand-in for opencode and compares what they register (tools, descriptions, schemas), what they
// add to the system prompt and what every call returns. calls.jsonl: {"tool": "sessions_search", "input": {...}} per
// line, "session" optional. Prints counts and times, never an answer. The logs are left out: nothing to catch up with.
import { appendFileSync, mkdtempSync, readFileSync, rmSync } from "node:fs"
import { homedir, tmpdir } from "node:os"
import { join, resolve } from "node:path"

const [indexArg, callsArg, ts = join(homedir(), "projects/opencode-tardigrade")] = process.argv.slice(2)
const indexDb = resolve(indexArg!)
const nowhere = mkdtempSync(join(tmpdir(), "tardigrade-plugin-"))
for (const v of ["SOURCE_DB", "CLAUDE_DIR", "ARCHIVE_DIRS", "CLAUDE_HISTORY", "WEB_DIRS", "ATUIN_DB", "FULL_HISTORY", "ZSH_HISTORY"]) process.env[`TARDIGRADE_${v}`] = join(nowhere, v)
process.env.TARDIGRADE_INDEX_DB = indexDb
// the TypeScript version looks for its shell history here
process.env.XDG_DATA_HOME = nowhere
process.env.HOME = nowhere

interface Tool { name: string; description: string; input: unknown; options: unknown; execute(input: unknown, context: object): Promise<{ content: string }> }

/** what a plugin does with opencode, and what comes of it */
async function load(plugin: { id: string; setup(ctx: object): Promise<(() => Promise<void>) | undefined> }, options: object) {
  const tools: Tool[] = []
  const hooks: ((event: any) => void)[] = []
  let disposed = 0
  const registration = { dispose: () => void disposed++ }
  const dispose = await plugin.setup({
    options,
    tool: { transform: (f: (editor: object) => void) => (f({ add: (t: Tool) => tools.push(t) }), registration) },
    session: { hook: (_: string, f: (event: any) => void) => (hooks.push(f), registration) },
  })
  const context = (names: string[]) => {
    const event = { sessionID: "ses_x", tools: Object.fromEntries(names.map((n) => [n, {}])), system: [] as object[] }
    for (const f of hooks) f(event)
    return event.system
  }
  return { id: plugin.id, tools, context, end: async () => (await dispose?.(), disposed) }
}

const old = await load((await import(join(ts, "src/index.ts"))).default, {
  sourceDb: join(nowhere, "x"), claudeProjectsDir: join(nowhere, "x"), archiveDirs: [], claudeHistory: false, webDirs: [], indexDb,
})
const command = process.env.TARDIGRADE_RS ?? join(import.meta.dir, "../target/release/tardigrade")
const t0 = performance.now()
const now = await load((await import("../opencode/index.ts")).default, { command })
const setup = performance.now() - t0

let bad = 0
function same(what: string, a: unknown, b: unknown) {
  const equal = JSON.stringify(a) === JSON.stringify(b)
  if (!equal) bad++
  console.log(`${equal ? "same" : "DIFF"} ${what}`)
}
const spec = ({ name, description, input, options }: Tool) => ({ name, description, input, options })
same("id", old.id, now.id)
same(`tools (${now.tools.length})`, old.tools.map(spec), now.tools.map(spec))
same("system block", old.context(["sessions_search"]), now.context(["sessions_search"]))
same("no system block without the tools", [old.context(["read"]), old.context([])], [now.context(["read"]), []])

const calls = readFileSync(callsArg!, "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l) as { tool: string; input: unknown; session?: string | null })
const times: [number[], number[]] = [[], []]
let different = 0
for (const c of calls) {
  const context = c.session ? { sessionID: c.session } : {}
  const answers = []
  for (const [i, p] of [old, now].entries()) {
    const t = performance.now()
    answers.push((await p.tools.find((t) => t.name === c.tool)!.execute(c.input, context)).content)
    times[i]!.push(performance.now() - t)
  }
  if (answers[0] !== answers[1]) (different++, process.env.OUT && appendFileSync(process.env.OUT, `${JSON.stringify({ call: c, answers })}\n`))
}
if (different) bad++
console.log(`${different ? "DIFF" : "same"} ${calls.length} calls${different ? `: ${different}` : ""}`)
// a call that is cancelled, one that can't work, one without input
const wrong = (p: typeof now) => Promise.all([p.tools.find((t) => t.name === "sessions_query")!.execute({ sql: "DELETE FROM turns" }, {}), p.tools.find((t) => t.name === "sessions_read")!.execute(undefined, {})])
same("errors", await wrong(old), await wrong(now))
const stop = new AbortController()
const cancelled = now.tools.find((t) => t.name === "sessions_query")!.execute({ sql: "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT COUNT(*) FROM n" }, { signal: stop.signal })
const t1 = performance.now()
setTimeout(() => stop.abort(), 200)
const text = (await cancelled).content
if (performance.now() - t1 > 2_000 || !text.startsWith("Error: ")) (bad++, console.log("DIFF a cancelled call goes on"))
else console.log("same a cancelled call ends")
same("disposed", await old.end(), await now.end())
const q = (l: number[], p: number) => l.toSorted((a, b) => a - b)[Math.floor(l.length * p)]!.toFixed(1)
console.log(`ms per call, median / p90: ts ${q(times[0], 0.5)} / ${q(times[0], 0.9)}, rust ${q(times[1], 0.5)} / ${q(times[1], 0.9)}; rust setup ${setup.toFixed(0)}`)
rmSync(nowhere, { recursive: true })
process.exit(bad ? 1 : 0)
