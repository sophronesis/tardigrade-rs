// Both versions on logs that change step by step: bun compare/grow.ts <work dir> [seed] [steps] [ts checkout]
//
// Takes a random sample of this machine's logs (read only) and plays it back into <work dir>: transcripts grow, also
// by half a line, shrink, move to the archive, get replaced or deleted, replies stream into opencode.db, memories
// change, history files are cut. After every step three indexes have to be equal:
//   ts      written by the TypeScript version
//   rust    written by one Rust server that stays up (now and then it is started again)
//   mixed   written by both in turns, by servers and by single commands
// Prints counts only, but <work dir> holds copies of private logs: delete it afterwards.
import { Database } from "bun:sqlite"
import { appendFileSync, copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, statSync, truncateSync, utimesSync, writeFileSync } from "node:fs"
import { homedir } from "node:os"
import { dirname, join, resolve } from "node:path"
import { compare } from "./index"

const [workArg, seedArg = "1", stepsArg = "100", ts = join(homedir(), "projects/opencode-tardigrade")] = process.argv.slice(2)
const rust = process.env.TARDIGRADE_RS ?? join(import.meta.dir, "../target/release/tardigrade")
const work = resolve(workArg!)
const { sync } = await import(join(ts, "src/indexer.ts"))
const { openIndex, Writer } = await import(join(ts, "src/store.ts"))
const { enableShell } = await import(join(ts, "src/sources/shell.ts"))

let state = Number(seedArg)
function random() {
  state = (state + 0x6d2b79f5) | 0
  let t = Math.imul(state ^ (state >>> 15), 1 | state)
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296
}
const int = (from: number, to: number) => from + Math.floor(random() * (to - from + 1))
const chance = (p: number) => random() < p
const pick = <T>(list: readonly T[]): T => list[int(0, list.length - 1)]!
function sample<T>(list: readonly T[], n: number): T[] {
  const rest = [...list]
  return Array.from({ length: Math.min(n, rest.length) }, () => rest.splice(int(0, rest.length - 1), 1)[0]!)
}

if (existsSync(work)) throw new Error("the work dir has to be a new one")
mkdirSync(work, { recursive: true, mode: 0o700 })
const at = (...p: string[]) => join(work, ...p)
const live = at("projects")
const archive = at("archive")
const put = (path: string, data: string | Buffer) => (mkdirSync(dirname(path), { recursive: true }), writeFileSync(path, data))
const ls = (dir: string) => (existsSync(dir) ? readdirSync(dir) : [])

// --- the sample ------------------------------------------------------------

const data = join(homedir(), ".local/share")
const realRoots = [join(homedir(), ".claude/projects"), join(data, "opencode-tardigrade/archive/claude-projects")]
/** the real databases are in use */
function reader(path: string) {
  const db = new Database(join(data, path), { readonly: true })
  db.exec("PRAGMA busy_timeout = 5000")
  return db
}
const real = reader("opencode-tardigrade/index.sqlite")
const flagged = new Set((real.query("SELECT DISTINCT session_id AS id FROM flagged").all() as { id: string }[]).map((r) => r.id))
real.close()

interface Transcript { rel: string; full: Buffer; live: number; archive: number }
const found: { root: string; rel: string; id: string; size: number }[] = []
for (const root of realRoots)
  for (const project of ls(root))
    for (const name of ls(join(root, project)))
      if (name.endsWith(".jsonl")) found.push({ root, rel: join(project, name), id: name.slice(0, -6), size: statSync(join(root, project, name)).size })
const fits = found.filter((f) => f.size > 500 && f.size < 1_500_000)
const agents = (f: (typeof found)[0]) => ls(join(f.root, f.rel.slice(0, -6), "subagents")).filter((n) => /^agent-.*\.jsonl$/.test(n))
const chosen = [...new Set([
  ...sample(fits, 25),
  ...sample(fits.filter((f) => agents(f).length), 8),
  ...sample(found.filter((f) => flagged.has(f.id) && f.size < 6_000_000), 4),
])]
const transcripts: Transcript[] = chosen.map((f) => ({ rel: f.rel, full: readFileSync(join(f.root, f.rel)), live: -1, archive: -1 }))
const metas: { path: string; text: string }[] = []
for (const f of chosen)
  for (const name of sample(agents(f), 4)) {
    const rel = join(f.rel.slice(0, -6), "subagents", name)
    if (statSync(join(f.root, rel)).size > 2_000_000) continue
    transcripts.push({ rel, full: readFileSync(join(f.root, rel)), live: -1, archive: -1 })
    const meta = join(f.root, rel.replace(/\.jsonl$/, ".meta.json"))
    if (existsSync(meta)) metas.push({ path: rel.replace(/\.jsonl$/, ".meta.json"), text: readFileSync(meta, "utf8") })
  }

const ids = new Set(chosen.map((f) => f.id))
const prompts = readFileSync(join(homedir(), ".claude/history.jsonl"), "utf8").split("\n").filter(Boolean)
const history = Buffer.from(prompts.filter((l) => ids.has(/"sessionId":"([^"]+)"/.exec(l)?.[1] ?? "") || chance(0.05)).join("\n") + "\n")
const prompted = new Set([...history.toString().matchAll(/"sessionId":"([^"]+)"/g)].map((m) => m[1]))
/** The one known difference: a session with nothing but its prompts loses them in the TypeScript version as soon as its
 *  transcript exists, in the Rust version once there is a whole line to put in their place. So those start with one */
const atLeast = (t: Transcript, n: number) => (prompted.has(t.rel.split("/")[1]!.replace(/\.jsonl$/, "")) ? Math.max(n, t.full.indexOf(10) + 1) : n)

const memories = sample(realRoots.flatMap((root) => ls(root).flatMap((project) => ls(join(root, project, "memory")).filter((n) => n.endsWith(".md")).map((name) => ({ root, project, name })))), 40)
  .map((m) => ({ ...m, text: readFileSync(join(m.root, m.project, "memory", m.name), "utf8") }))

const exported = ls(join(data, "opencode-tardigrade/web")).at(-1)
const webRoot = join(data, "opencode-tardigrade/web", exported ?? "")
const conversations = (exported ? sample(JSON.parse(readFileSync(join(webRoot, "conversations.json"), "utf8")) as any[], 40) : []).map((c) => ({ ...c, upTo: 0 }))
const webMemory = ls(join(webRoot, "memories")).filter((n) => n.endsWith(".json")).map((n) => ({ name: n, value: JSON.parse(readFileSync(join(webRoot, "memories", n), "utf8")) }))

const realOc = reader("opencode/opencode.db")
const oc = new Database(at("opencode.db"), { create: true })
oc.exec("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = OFF")
for (const t of ["session_v2", "session_message", "session_part"]) oc.exec((realOc.query("SELECT sql FROM sqlite_master WHERE name = ?").get(t) as { sql: string }).sql)
oc.exec("CREATE INDEX by_session ON session_message (session_id, seq)")
type Row = Record<string, any>
const insert = (db: Database, t: string, r: Row) => db.query(`INSERT OR REPLACE INTO ${t} (${Object.keys(r).join(", ")}) VALUES (${Object.keys(r).map(() => "?").join(", ")})`).run(...Object.values(r))
const chats = sample(realOc.query("SELECT * FROM session_v2 s WHERE (SELECT COUNT(*) FROM session_message m WHERE m.session_id = s.id) BETWEEN 1 AND 250").all() as Row[], 30).map((session) => ({
  session,
  messages: (realOc.query("SELECT * FROM session_message WHERE session_id = ? ORDER BY seq").all(session.id) as Row[]).map((m) => ({ m, parts: realOc.query("SELECT * FROM session_part WHERE message_id = ? ORDER BY ordinal").all(m.id) as Row[] })),
  at: -1,
  open: -1,
}))
realOc.close()

const realAtuin = reader("atuin/history.db")
const runs = realAtuin.query("SELECT * FROM history ORDER BY timestamp DESC LIMIT 1500 OFFSET ?").all(int(0, 30_000)).reverse() as Row[]
const atuin = new Database(at("atuin.db"), { create: true })
atuin.exec("PRAGMA journal_mode = WAL")
atuin.exec((realAtuin.query("SELECT sql FROM sqlite_master WHERE name = 'history'").get() as { sql: string }).sql)
realAtuin.close()
const some = (path: string, bytes: number) => {
  const all = readFileSync(path)
  const from = int(0, Math.max(0, all.length - bytes))
  return all.subarray(from, from + bytes)
}
const logs = [
  { path: at("history.jsonl"), full: history, at: 0 },
  { path: at("fullhistory"), full: some(join(homedir(), "zsh/.fullhistory"), 150_000), at: 0 },
  { path: at("zsh_history"), full: some(join(homedir(), ".zsh_history"), 60_000), at: 0 },
]
let run = 0

// --- what can happen -------------------------------------------------------

/** cut at a line's end half of the time; the other half is what a reader sees while a line is being written */
function step(full: Buffer, from: number): number {
  const to = Math.min(full.length, from + (chance(0.25) ? full.length : chance(0.5) ? int(1, 4_000) : int(1, 200_000)))
  const end = full.indexOf(10, to)
  return chance(0.5) && end >= 0 ? end + 1 : to
}

function grow(t: Transcript, where: "live" | "archive") {
  const path = join(where === "live" ? live : archive, t.rel)
  const from = Math.max(0, t[where])
  const to = atLeast(t, step(t.full, from))
  mkdirSync(dirname(path), { recursive: true })
  appendFileSync(path, t.full.subarray(from, to))
  t[where] = to
}

const present = (where: "live" | "archive") => transcripts.filter((t) => t[where] >= 0)
const drop = (t: Transcript, where: "live" | "archive") => (rmSync(join(where === "live" ? live : archive, t.rel), { force: true }), (t[where] = -1))

function say(chat: (typeof chats)[0], n: number, streaming: boolean) {
  const { id } = chat.session
  if (chat.at < 0) insert(oc, "session_v2", chat.session)
  chat.at = Math.max(0, chat.at)
  chat.open = -1
  for (; n > 0 && chat.at < chat.messages.length; n--, chat.at++) {
    const { m, parts } = chat.messages[chat.at]!
    const cut = streaming && n === 1 && m.type === "assistant"
    if (cut) {
      const { time, content, ...d } = JSON.parse(m.data)
      const some = Array.isArray(content) ? { content: content.slice(0, int(0, content.length)) } : {}
      insert(oc, "session_message", { ...m, data: JSON.stringify({ ...d, time: { ...time, completed: undefined }, ...some }) })
      chat.open = chat.at
    } else insert(oc, "session_message", m)
    for (const p of cut ? parts.slice(0, int(0, parts.length)) : parts) insert(oc, "session_part", p)
  }
  oc.query("UPDATE session_v2 SET time_updated = ? WHERE id = ?").run(chance(0.5) ? Date.now() : chat.session.time_updated, id)
}

const memoryPath = (m: (typeof memories)[0], root: string) => join(root, m.project, "memory", m.name)
let exports = 0
function exportWeb(name: string) {
  for (const c of conversations) if (chance(0.5)) c.upTo = Math.min(c.chat_messages.length, c.upTo + int(1, 20))
  const now = conversations.filter((c) => c.upTo).map(({ upTo, ...c }) => ({ ...c, chat_messages: c.chat_messages.slice(0, upTo), summary: chance(0.8) ? c.summary : "" }))
  put(at("web", name, "conversations.json"), JSON.stringify(now))
  for (const m of webMemory) {
    const value = Object.fromEntries(Object.entries(m.value).map(([k, v]) => [k, typeof v === "string" && /memory/.test(k) && chance(0.5) ? `${v}\nversion ${exports}` : v]))
    put(at("web", name, "memories", m.name), JSON.stringify(value))
  }
}

let away = false
const EVENTS: Record<string, [weight: number, () => void]> = {
  "transcript grows": [30, () => grow(pick(present("live").length && chance(0.7) ? present("live") : transcripts), "live")],
  "archive copy grows": [5, () => grow(pick(transcripts), "archive")],
  "transcript cut": [2, () => {
    const t = pick(present("live").length ? present("live") : transcripts)
    if (t.live < 0) return
    truncateSync(join(live, t.rel), (t.live = atLeast(t, int(0, t.live))))
  }],
  "transcript deleted": [3, () => present("live").length && drop(pick(present("live")), "live")],
  "transcript moved to the archive": [3, () => {
    const t = pick(present("live").length ? present("live") : transcripts)
    if (t.live < 0) return
    put(join(archive, t.rel), t.full.subarray(0, (t.archive = chance(0.5) ? t.live : atLeast(t, int(0, t.live)))))
    if (chance(0.7)) drop(t, "live")
  }],
  "session in a second project": [2, () => {
    const t = pick(transcripts)
    if (t.rel.includes("/subagents/")) return
    const project = pick(transcripts).rel.split("/")[0]!
    put(join(live, project, t.rel.split("/")[1]!), t.full.subarray(0, atLeast(t, int(0, t.full.length))))
  }],
  "transcript replaced": [1, () => {
    const [t, other] = [pick(transcripts), pick(transcripts)]
    if (t.live < 0) return
    t.full = other.full
    put(join(live, t.rel), t.full.subarray(0, (t.live = atLeast(t, int(0, t.full.length)))))
  }],
  "transcript touched": [2, () => {
    const t = pick(present("live").length ? present("live") : transcripts)
    if (t.live >= 0) utimesSync(join(live, t.rel), new Date(), new Date())
  }],
  "agent description": [5, () => {
    if (!metas.length) return
    const m = pick(metas)
    put(join(live, m.path), m.text)
  }],
  "history file grows": [12, () => {
    const l = pick(logs)
    const to = step(l.full, l.at)
    appendFileSync(l.path, l.full.subarray(l.at, to))
    l.at = to
  }],
  "history file cut": [2, () => {
    const l = pick(logs)
    if (l.at) writeFileSync(l.path, l.full.subarray(int(0, l.at), l.at))
  }],
  "atuin": [8, () => {
    for (let n = int(1, 30); n && run < runs.length; n--) {
      const r = runs[run++]!
      insert(atuin, "history", chance(0.2) ? { ...r, exit: -1, duration: -1 } : r)
    }
    for (const r of sample(runs.slice(0, run), 3)) {
      if (chance(0.5)) insert(atuin, "history", r)
      else if (chance(0.3)) insert(atuin, "history", { ...r, deleted_at: 1 })
    }
  }],
  "opencode session goes on": [16, () => say(pick(chats), int(1, 12), chance(0.4))],
  "opencode reply finished": [6, () => {
    const chat = chats.find((c) => c.open >= 0)
    if (!chat) return
    chat.at = chat.open
    say(chat, 1, false)
  }],
  "opencode session renamed": [2, () => oc.query("UPDATE session_v2 SET title = title || ' x' WHERE id = ?").run(pick(chats).session.id)],
  "opencode session deleted": [1, () => {
    const chat = pick(chats)
    for (const [t, c] of [["session_v2", "id"], ["session_message", "session_id"], ["session_part", "session_id"]]) oc.query(`DELETE FROM ${t} WHERE ${c} = ?`).run(chat.session.id)
    if (chat.at >= 0) chat.at = -1
  }],
  "opencode checkpoint": [2, () => oc.exec("PRAGMA wal_checkpoint(TRUNCATE)")],
  "memory written": [8, () => {
    if (!memories.length) return
    const m = pick(memories)
    if (chance(0.4)) m.text += chance(0.5) ? `\nline ${int(1, 9)}` : "\r\n"
    if (chance(0.1)) m.text = m.text.replace(/^name: .*/m, `name: ${chance(0.5) ? '"renamed"' : ""}`)
    put(memoryPath(m, chance(0.85) ? live : archive), m.text)
  }],
  "memory deleted": [3, () => memories.length && rmSync(memoryPath(pick(memories), live), { force: true })],
  "web export": [2, () => conversations.length && exportWeb(`2026-${String(1 + (exports++ % 11)).padStart(2, "0")}-01`)],
  "web export changed": [2, () => exports && exportWeb(ls(at("web")).at(-1)!)],
  "transcripts not readable": [1, () => existsSync(live) && (renameSync(live, `${live}.away`), (away = true))],
}
const lots = Object.entries(EVENTS).flatMap(([name, [weight]]) => Array<string>(weight).fill(name))

// --- the three indexes -----------------------------------------------------

const index = { ts: at("ts.sqlite"), rust: at("rust.sqlite"), mixed: at("mixed.sqlite") }
for (const path of Object.values(index)) {
  const db = openIndex(path)
  enableShell(db, new Writer(db), true, ["git", "nix", "ls", "cd", "ssh", "docker", "python3"])
  // a finished migration of the TypeScript version. It marks an empty index too, the Rust version one with models in it
  db.query("INSERT INTO meta (key, value) VALUES ('model_backfill_v1', 'done')").run()
  db.close()
}
const paths = { source: at("opencode.db"), history: at("history.jsonl"), atuin: at("atuin.db"), full: at("fullhistory"), zsh: at("zsh_history") }
function tsSync(indexDb: string) {
  const opts = {
    sourceDb: paths.source, indexDb, claudeProjectsDir: live, archiveDirs: [archive], claudeHistory: paths.history, webDirs: [at("web")],
    shell: { atuinDb: paths.atuin, fullHistory: paths.full, zshHistory: paths.zsh }, excludeAgentPrefixes: ["opencode-memory-"],
  }
  // a transcript that ends in half a line counts as not done: the other sources only come with the next sync
  while (!sync(opts).done);
}
// nothing of this process's environment but PATH: no way to the real index
const env = (indexDb: string) => ({
  PATH: process.env.PATH!, HOME: work, TARDIGRADE_INDEX_DB: indexDb, TARDIGRADE_SESSION_ID: "", TARDIGRADE_SOURCE_DB: paths.source, TARDIGRADE_CLAUDE_DIR: live, TARDIGRADE_ARCHIVE_DIRS: archive,
  TARDIGRADE_CLAUDE_HISTORY: paths.history, TARDIGRADE_WEB_DIRS: at("web"), TARDIGRADE_ATUIN_DB: paths.atuin, TARDIGRADE_FULL_HISTORY: paths.full, TARDIGRADE_ZSH_HISTORY: paths.zsh,
})
const CALL = JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: "sessions_query", arguments: { sql: "SELECT COUNT(*) AS n FROM turns" } } }) + "\n"

class Server {
  private child
  private lines
  constructor(private readonly db: string) {
    this.child = Bun.spawn([rust, "mcp"], { env: env(db), stdin: "pipe", stdout: "pipe", stderr: "inherit" })
    this.lines = this.child.stdout.getReader()
  }
  async call() {
    this.child.stdin.write(CALL)
    await this.child.stdin.flush()
    let text = ""
    while (!text.endsWith("\n")) {
      const { value, done } = await this.lines.read()
      if (done) throw new Error("the server ended")
      text += new TextDecoder().decode(value)
    }
    if (text.includes("syncWarning") || text.includes("isError")) throw new Error(`the server answered: ${text.slice(0, 300)}`)
  }
  async stop() {
    this.child.stdin.end()
    await this.child.exited
  }
  async again() {
    await this.stop()
    return new Server(this.db)
  }
}
async function command(...args: string[]) {
  const p = Bun.spawn([rust, ...args], { env: env(index.mixed), stdin: args[0] === "mcp" ? new Blob([CALL]) : "ignore", stdout: "ignore", stderr: "inherit" })
  if (await p.exited) throw new Error(`tardigrade ${args[0]} failed`)
}

let [one, two] = [new Server(index.rust), new Server(index.mixed)]
// a server syncs once on its own when it starts: not while the first changes are being made
await Promise.all([one.call(), two.call()])
await Bun.sleep(100)
const writers: Record<string, () => unknown> = {
  "ts": () => tsSync(index.mixed),
  "rust server": () => two.call(),
  "rust sync": () => command("sync"),
  "rust single call": () => command("mcp"),
}
const seen: Record<string, number> = {}
const count = (what: string) => (seen[what] = (seen[what] ?? 0) + 1)
let bad = 0
const steps = Number(stepsArg)
for (let i = 1; i <= steps && !bad; i++) {
  if (away) (rmSync(live, { recursive: true, force: true }), renameSync(`${live}.away`, live), (away = false))
  const did: string[] = []
  for (let n = i === steps ? 0 : int(1, 6); n && !away; n--) {
    const name = pick(lots)
    EVENTS[name]![1]()
    did.push(name)
    count(name)
  }
  if (i === steps) {
    // everything to its end
    for (const t of transcripts) (drop(t, "live"), put(join(live, t.rel), t.full), (t.live = t.full.length))
    for (const c of chats) say(c, c.messages.length, false)
    for (const l of logs) writeFileSync(l.path, l.full)
  }
  if (chance(0.1)) (one = await one.again(), count("server started again"))
  if (chance(0.1)) two = await two.again()
  const writer = pick(Object.keys(writers))
  count(`mixed: ${writer}`)
  tsSync(index.ts)
  await one.call()
  await writers[writer]!()
  for (const other of [index.rust, index.mixed]) {
    const diffs = compare(index.ts, other, 60_000).filter((r) => r.diff)
    if (!diffs.length) continue
    bad++
    console.log(`step ${i}: ts and ${other === index.rust ? "rust" : "mixed"} differ after ${did.join(", ")} (${writer})`)
    for (const d of diffs) console.log(`  ${d.what}: ${d.diff} ${d.more}`)
  }
}
await one.stop()
await two.stop()
for (const [name, path] of Object.entries(index)) {
  const db = new Database(path)
  db.exec("INSERT INTO turns_fts(turns_fts) VALUES('integrity-check')")
  if ((db.query("PRAGMA integrity_check").get() as any).integrity_check !== "ok") (bad++, console.log(`${name}: integrity check failed`))
  db.close()
}
const size = new Database(index.ts, { readonly: true }).query("SELECT source, COUNT(*) AS n FROM turns GROUP BY 1").all() as { source: string; n: number }[]
console.log(`seed ${seedArg}: ${bad ? "DIFFERENT" : "equal"} after ${steps} steps, turns: ${size.map((s) => `${s.source} ${s.n}`).join(", ")}`)
if (process.env.EVENTS) console.log(seen)
process.exit(bad ? 1 : 0)
