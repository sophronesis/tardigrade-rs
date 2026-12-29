// How long both versions take, the numbers in the README: bun compare/bench.ts <work dir> [rounds] [calls.jsonl] [ts checkout]
//
// Copies the logs of this machine into <work dir>, lets each version index them from scratch, then talks to its MCP
// server over stdin/stdout like Claude Code does, on the same index for both. The versions take turns, every round
// starts with new copies. calls.jsonl: tool calls to repeat, one {"tool", "input"} per line. Prints times, never a
// content, and writes them to OUT as JSON (what compare/charts.ts draws). <work dir> holds copies of private logs:
// delete it afterwards.
import { Database } from "bun:sqlite"
import { appendFileSync, copyFileSync, existsSync, mkdirSync, readFileSync, rmSync } from "node:fs"
import { cpus, homedir } from "node:os"
import { join, resolve } from "node:path"

const [workArg, roundsArg = "3", callsArg, ts = join(homedir(), "projects/opencode-tardigrade")] = process.argv.slice(2)
const work = resolve(workArg!)
const rust = process.env.TARDIGRADE_RS ?? join(import.meta.dir, "../target/release/tardigrade")
const { optsFromEnv } = await import(join(ts, "src/env.ts"))
const { openIndex, Writer } = await import(join(ts, "src/store.ts"))
const { enableShell } = await import(join(ts, "src/sources/shell.ts"))

const VERSIONS = {
  ts: { mcp: [process.execPath, join(ts, "src/mcp.ts")], sync: [process.execPath, join(ts, "src/cli.ts"), "sync"] },
  rust: { mcp: [rust, "mcp"], sync: [rust, "sync"] },
}
type Version = keyof typeof VERSIONS

if (existsSync(work)) throw new Error("the work dir has to be a new one")
mkdirSync(work, { recursive: true, mode: 0o700 })
/** the files behind links too: nothing in the copy may change while this runs */
const cp = (from: string, to: string) => existsSync(from) && Bun.spawnSync(["cp", "-aL", "--reflink=auto", from, to], { stderr: "inherit" })
/** the real databases are in use */
function snapshot(from: string, to: string) {
  if (!existsSync(from)) return
  const db = new Database(from, { readonly: true })
  db.exec("PRAGMA busy_timeout = 5000")
  db.query("VACUUM INTO ?").run(to)
  db.close()
}

const logs = join(work, "logs")
mkdirSync(logs)
const real = optsFromEnv()
snapshot(real.sourceDb, join(logs, "opencode.db"))
snapshot(real.shell.atuinDb, join(logs, "atuin.db"))
cp(real.claudeProjectsDir, join(logs, "projects"))
real.archiveDirs.forEach((d: string, i: number) => cp(d, join(logs, `archive${i}`)))
real.webDirs.forEach((d: string, i: number) => cp(d, join(logs, `web${i}`)))
cp(real.claudeHistory, join(logs, "history.jsonl"))
cp(real.shell.fullHistory, join(logs, "fullhistory"))
cp(real.shell.zshHistory, join(logs, "zsh_history"))

const env = (dir: string) => ({
  ...process.env,
  TARDIGRADE_INDEX_DB: join(dir, "index.sqlite"), TARDIGRADE_SOURCE_DB: join(dir, "opencode.db"), TARDIGRADE_CLAUDE_DIR: join(dir, "projects"),
  TARDIGRADE_ARCHIVE_DIRS: real.archiveDirs.map((_: string, i: number) => join(dir, `archive${i}`)).join(":"), TARDIGRADE_WEB_DIRS: real.webDirs.map((_: string, i: number) => join(dir, `web${i}`)).join(":"),
  TARDIGRADE_CLAUDE_HISTORY: join(dir, "history.jsonl"), TARDIGRADE_ATUIN_DB: join(dir, "atuin.db"), TARDIGRADE_FULL_HISTORY: join(dir, "fullhistory"), TARDIGRADE_ZSH_HISTORY: join(dir, "zsh_history"),
  TARDIGRADE_SESSION_ID: "",
})

class Server {
  private child
  private lines
  constructor(command: string[], dir: string) {
    this.child = Bun.spawn(command, { env: env(dir), stdin: "pipe", stdout: "pipe", stderr: "ignore" })
    this.lines = this.child.stdout.getReader()
  }
  /** from the request to the last byte of the answer */
  async ask(method: string, params: object): Promise<{ ms: number; result: any }> {
    const request = JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }) + "\n"
    const chunks: Uint8Array[] = []
    const start = performance.now()
    this.child.stdin.write(request)
    this.child.stdin.flush()
    do {
      const { value, done } = await this.lines.read()
      if (done) throw new Error("the server ended")
      chunks.push(value)
    } while (chunks.at(-1)!.at(-1) !== 10)
    const ms = performance.now() - start
    return { ms, result: JSON.parse(Buffer.concat(chunks).toString()).result }
  }
  async call(name: string, args: object) {
    const { ms, result } = await this.ask("tools/call", { name: `sessions_${name}`, arguments: args })
    const text = result.content[0].text as string
    if (text.includes('"syncWarning"')) throw new Error("the index was not up to date")
    return { ms, text, failed: result.isError === true }
  }
  /** MB that belong to this process alone */
  memory = () => Number(/RssAnon:\s+(\d+)/.exec(readFileSync(`/proc/${this.child.pid}/status`, "utf8"))![1]) / 1024
  async stop() {
    this.child.stdin.end()
    await this.child.exited
  }
}
async function start(v: Version, dir: string): Promise<[Server, number]> {
  const t = performance.now()
  const server = new Server(VERSIONS[v].mcp, dir)
  await server.ask("initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "bench", version: "0" } })
  return [server, performance.now() - t]
}

const rounds = Number(roundsArg)
const times: Record<string, Record<Version, number[]>> = {}
const note = (what: string, v: Version, value: number) => ((times[what] ??= { ts: [], rust: [] })[v].push(value), value)
const calls = callsArg ? [...new Set(readFileSync(callsArg, "utf8").split("\n").filter(Boolean))].map((l) => JSON.parse(l) as { tool: string; input: object }) : []
/** per call: the time, and a hash of what came back */
const repeated = calls.map(() => ({ ts: 0, rust: 0, answer: { ts: "", rust: "" }, failed: false }))
const SEARCHES = ["timeout", "sqlite AND index", '"package.json"', "docker OR podman", '"permission denied"']
const SESSION = "00000000-0000-4000-8000-00000000be7c"

const shared = join(work, "index.sqlite")

async function round(r: number, v: Version, dir: string, progress: (share: number, what: string) => void) {
  progress(0, "index from scratch")
  cp(logs, dir)
  // both start with the files in memory: this is not about the disk
  Bun.spawnSync(["sh", "-c", 'find "$0" -type f -exec cat {} + > /dev/null', dir])
  const path = join(dir, "index.sqlite")
  const index = openIndex(path)
  // the zsh history is off until somebody turns it on
  index.transaction(() => enableShell(index, new Writer(index), true, [])).immediate()
  index.close()
  const t = performance.now()
  if (Bun.spawnSync(VERSIONS[v].sync, { env: env(dir), stdout: "ignore", stderr: "inherit" }).exitCode) throw new Error(`${v}: sync failed`)
  note("whole index from scratch", v, performance.now() - t)
  // from here on the same index for both: a memory is dated by its file, which is as old as the copy
  const built = new Database(path)
  built.exec("PRAGMA wal_checkpoint(TRUNCATE)")
  built.close()
  if (existsSync(shared)) copyFileSync(shared, path)
  else copyFileSync(path, shared)

  progress(0.6, "calls")
  for (let i = 0; i < 9; i++) {
    const [server, ms] = await start(v, dir)
    note("server start", v, ms)
    note("first answer in a new session", v, ms + (await server.call("search", { query: SEARCHES[0] })).ms)
    await server.stop()
  }

  const [server] = await start(v, dir)
  await server.call("list", { limit: 1 })
  await Bun.sleep(400)
  for (let i = 0; i < 25; i++) note("call, nothing new in the logs", v, (await server.call("list", { limit: 1 })).ms)
  for (let i = 0; i < 25; i++) note("search", v, (await server.call("search", { query: SEARCHES[i % 5] })).ms)
  note("private memory, MB", v, server.memory())
  // each call once per version, a part of them in every round
  for (const [i, { tool, input }] of calls.entries()) {
    if (i % rounds !== r) continue
    const { ms, text, failed } = await server.call(tool.replace("sessions_", ""), input)
    const call = repeated[i]!
    call[v] = ms
    call.answer[v] = Bun.hash(text).toString(16)
    call.failed ||= failed
  }

  // a session goes on: one question and one reply more in its transcript before every call
  const project = join(dir, "projects/-bench")
  mkdirSync(project, { recursive: true })
  const line = (type: string, id: string, content: unknown) =>
    JSON.stringify({ type, uuid: `${type}-${id}`, timestamp: new Date().toISOString(), cwd: "/bench", sessionId: SESSION, message: { role: type, content } }) + "\n"
  const say = (i: number) =>
    appendFileSync(join(project, `${SESSION}.jsonl`), line("user", `${i}`, `question ${i}`) + line("assistant", `${i}`, [{ type: "text", text: `benchword${i} ${"some reply text ".repeat(120)}` }]))
  for (let i = 0; i < 200; i++) say(i)
  await server.call("list", { limit: 1 })
  for (let i = 200; i < 215; i++) {
    say(i)
    const { ms, text } = await server.call("search", { query: `benchword${i}`, limit: 1 })
    if (!text.includes(SESSION)) throw new Error(`${v}: did not find what was just written`)
    note("search right after a transcript grew", v, ms)
  }
  // the user types something in a shell
  for (let i = 0; i < 9; i++) {
    const now = new Date()
    const local = new Date(now.getTime() - now.getTimezoneOffset() * 60_000).toISOString().slice(0, 19)
    const off = -now.getTimezoneOffset()
    const zone = `${off < 0 ? "-" : "+"}${String(Math.floor(Math.abs(off) / 60)).padStart(2, "0")}${String(Math.abs(off) % 60).padStart(2, "0")}`
    appendFileSync(join(dir, "fullhistory"), `4242 ${local}${zone} ls zshword${i} -la\n`)
    const { ms, text } = await server.call("search", { query: `zshword${i}`, source: "shell/zsh", limit: 1 })
    if (!text.includes(`zshword${i}`) || text.includes('"hits":[]')) throw new Error(`${v}: did not find the command`)
    note("call after a zsh command", v, ms)
  }
  note("private memory after a zsh command, MB", v, server.memory())
  await server.stop()
}

let size: { turns: number; sessions: number; bytes: number } | undefined
for (let r = 0; r < rounds; r++)
  for (const [i, v] of (r % 2 ? (["rust", "ts"] as const) : (["ts", "rust"] as const)).entries()) {
    const dir = join(work, "run")
    await round(r, v, dir, (share, what) => console.error(`${r * 2 + i + share}/${rounds * 2} round ${r + 1}, ${v}: ${what}`))
    const db = new Database(join(dir, "index.sqlite"), { readonly: true })
    const n = (sql: string) => Object.values(db.query(sql).get() as object)[0] as number
    size ??= { turns: n("SELECT COUNT(*) FROM turns"), sessions: n("SELECT COUNT(*) FROM sessions"), bytes: n("PRAGMA page_count") * n("PRAGMA page_size") }
    db.close()
    rmSync(dir, { recursive: true })
  }
console.error(`${rounds * 2}/${rounds * 2} done`)

const at = (list: number[], p: number) => list.toSorted((a, b) => a - b)[Math.min(list.length - 1, Math.floor(list.length * p))]!
const short = (x: number) => Number(x.toPrecision(x < 100 ? 3 : 4))
const both = (f: (v: Version) => number) => ({ ts: short(f("ts")), rust: short(f("rust")) })
const medians = Object.fromEntries(Object.entries(times).map(([what, t]) => [what, both((v) => at(t[v], 0.5))]))
const real_calls = Object.fromEntries(
  [...new Set(calls.map((c) => c.tool))].map((tool) => {
    const of = repeated.filter((_, i) => calls[i]!.tool === tool)
    return [tool, { ts: of.map((r) => short(r.ts)), rust: of.map((r) => short(r.rust)) }]
  }),
)
const different = repeated.filter((r) => r.answer.ts !== r.answer.rust).length

console.log(`${size!.turns} turns, ${size!.sessions} sessions, index ${(size!.bytes / 1e6).toFixed(0)} MB, ${rounds} rounds, medians`)
const row = (what: string, m: Record<Version, number>) => console.log(what.padEnd(44), `${m.ts}`.padStart(8), `${m.rust}`.padStart(8), `${(m.ts / m.rust).toFixed(1)}x`.padStart(7))
for (const [what, m] of Object.entries(medians)) row(what, m)
for (const [tool, t] of Object.entries(real_calls)) for (const p of [0.5, 0.9]) row(`${t.ts.length} repeated ${tool}, p${p * 100}`, both((v) => at(t[v], p)))
if (calls.length) console.log(`repeated calls: ${different} of ${calls.length} answered differently, ${repeated.filter((r) => r.failed).length} are errors in both`)
if (process.env.OUT) await Bun.write(process.env.OUT, JSON.stringify({ date: new Date().toISOString().slice(0, 10), cpu: cpus()[0]!.model, bun: Bun.version, ...size!, rounds, medians, real_calls }, null, 1) + "\n")
