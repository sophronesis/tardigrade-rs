/**
 * tardigrade for opencode (V2 plugin API): the four sessions_* tools and the system block.
 *
 * A plugin has to be JavaScript, everything else is in the binary: each call starts `tardigrade mcp`, hands it one
 * request and takes the answer. The process catches up with the logs first and is gone afterwards, so there is no
 * server to look after when opencode loads the plugin again, and opencode itself never waits for a query.
 *
 * Options (opencode.json plugins[].options):
 *   command       the binary            (default ~/.local/bin/tardigrade, where bin/install puts it)
 *   injectPrompt  add the system block  (default true)
 * The paths of the logs and the index come from the TARDIGRADE_* variables, like for the CLI.
 */

import { spawn } from "node:child_process"
import { homedir } from "node:os"
import { join } from "node:path"

function systemBlock(sessionID: string): string {
  return [
    "# Session log (raw memory)",
    "Every past opencode and Claude Code session on this machine (all projects) is kept verbatim - user turns, assistant replies, reasoning, tool calls with their full input and output - and indexed for search through the sessions_* tools (each hit says its source: opencode, claude, archive = older Claude Code conversations recovered from backups, some only as the user's prompts, web = claude.ai chats from the data export; plus every version of the curated memories, deleted ones included: claude-memory = Claude Code auto-memory files, web-memory = claude.ai's memory; and, if turned on, shell/zsh = commands the user typed in zsh, with cwd and exit code where known, credentials redacted. Those rarely rank next to session text: set source \"shell/zsh\" when asking what the user ran by hand):",
    "- sessions_search: FTS5 full-text search, returns sessionId + seq + snippet",
    "- sessions_read: verbatim window of turns around a seq",
    "- sessions_list: sessions by date/project, newest first",
    "- sessions_query: read-only SQL over sessions/turns (turns.model = model per turn where known, NULL on web/prompt-history/memory/shell)",
    "This log is the lossless ground truth. Curated memory (memory_* tools, MEMORY.md) is a distilled summary that can miss details or be stale. Search the log when the user refers to earlier work (\"last time\", \"that error\", \"what did we decide about X\", \"how did we fix Y\"), when you need an exact command, path, error message, config value or decision from a past session, or when curated memory is missing or may be outdated.",
    "How: sessions_search with distinctive terms first (quote terms with '-', '.', '/' or ':'), sessions_read around the best hits (seq-5..seq+10), refine and repeat; use sessions_query for counts and date ranges. Prefer the most recent evidence and state the session date when you rely on it. Verify against the current state of files before acting on old facts.",
    `Your own session (${sessionID}) is in the log too: its turns since the last compaction are left out of every result (you have them), the part compacted away stays searchable. Turns that ran right after a safeguards flag are left out as well (skippedFlagged): they get the session reading them flagged too.`,
  ].join("\n")
}

/** one request to a server of its own. `session` is the calling one: its turns since the last compaction are left out */
async function ask(command: string, method: string, params: object, session = "", signal?: AbortSignal): Promise<any> {
  const line = await new Promise<string>((resolve, reject) => {
    const child = spawn(command, ["mcp"], { env: { ...process.env, TARDIGRADE_SESSION_ID: session }, signal })
    let [out, err] = ["", ""]
    // the answer is one line. No need to wait for the end of the process, it still tidies up
    child.stdout.setEncoding("utf8").on("data", (chunk) => (out += chunk).endsWith("\n") && resolve(out))
    child.stderr.setEncoding("utf8").on("data", (chunk) => (err += chunk))
    child.stdin.on("error", () => {}) // it ended before it read the request: "close" says why
    child.on("error", reject)
    child.on("close", (code) => reject(new Error(`${command} ended without an answer (${code}) ${err.trim()}`)))
    child.stdin.end(`${JSON.stringify({ jsonrpc: "2.0", id: 1, method, params })}\n`)
  })
  const { result, error } = JSON.parse(line)
  if (error) throw new Error(error.message)
  return result
}

const message = (e: unknown) => (e instanceof Error ? e.message : String(e))

export default {
  id: "tardigrade",
  async setup(ctx: any) {
    const o = (ctx.options ?? {}) as Record<string, unknown>
    const command = typeof o.command === "string" ? o.command : join(homedir(), ".local/bin/tardigrade")

    const { tools } = (await ask(command, "tools/list", {})) as { tools: { name: string; description: string; inputSchema: object }[] }
    // whatever was logged while nothing ran; nobody waits for it
    spawn(command, ["sync"], { stdio: "ignore" }).on("error", () => {})

    const registrations: { dispose: () => Promise<void> | void }[] = []
    registrations.push(
      await ctx.tool.transform((editor: any) => {
        for (const { name, description, inputSchema } of tools) {
          editor.add({
            name,
            description,
            input: inputSchema,
            options: { codemode: false },
            async execute(input: unknown, context?: { sessionID?: unknown; signal?: AbortSignal }) {
              try {
                const session = typeof context?.sessionID === "string" ? context.sessionID : ""
                const result = await ask(command, "tools/call", { name, arguments: input ?? {} }, session, context?.signal)
                return { content: result.content[0].text as string }
              } catch (e) {
                return { content: `Error: ${message(e)}` }
              }
            },
          })
        }
      }),
    )

    if (o.injectPrompt !== false) {
      registrations.push(
        await ctx.session.hook("context", (event: any) => {
          // only where the tools are actually available (memory-plugin forks run sandboxed)
          if (!event.tools || !("sessions_search" in event.tools)) return
          event.system.push({ type: "text", text: systemBlock(event.sessionID) })
        }),
      )
    }

    return async () => {
      for (const r of registrations.reverse()) {
        try {
          await r.dispose()
        } catch {}
      }
    }
  },
}
