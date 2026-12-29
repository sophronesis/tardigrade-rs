# tardigrade-rs

The Rust version of [opencode-tardigrade](https://github.com/sophronesis/opencode-tardigrade): raw-log
memory for coding agents, as one binary with the MCP server and the CLI in it, and a thin opencode plugin.

Same index file (schema v5), same four tools (`sessions_list`, `sessions_search`, `sessions_read`,
`sessions_query`), same answers byte for byte. Both versions can work on one index at the same time.

What the tools do, where the logs are and what the sources mean is in the README of the TypeScript version.

## How much faster

A call 3 to 9 times, building the whole index 2 times.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/speed-dark.svg">
  <img src="docs/speed-light.svg" width="760" alt="Bar chart, TypeScript to Rust. Server start 16.8 to 1.3 ms, first answer in a new session 86.7 to 25.2 ms, search 31.4 to 7.2 ms, SQL query 99.9 to 30.1 ms, call after a zsh command 315 to 53.9 ms, whole index from scratch 28.1 to 12.7 s">
</picture>

On a copy of real logs (196,819 turns, 4,687 sessions, 494 MB index), Ryzen 9 7940HS laptop, bun 1.4.5. Both MCP
servers are driven over stdin/stdout like Claude Code does it. Medians of 3 rounds, the calls from real sessions ran
once per version. `compare/bench.ts` does the same with your logs, `compare/charts.ts` draws the chart from its
numbers ([docs/bench.json](docs/bench.json)).

| | TypeScript | Rust | faster |
|---|---:|---:|---:|
| server start | 16.8 ms | 1.3 ms | 13x |
| first answer in a new session | 86.7 ms | 25.2 ms | 3.4x |
| call, nothing new in the logs | 18.1 ms | 2.4 ms | 7.5x |
| search | 31.4 ms | 7.2 ms | 4.4x |
| search right after a transcript grew | 29.6 ms | 3.2 ms | 9.3x |
| call after a zsh command | 315 ms | 53.9 ms | 5.8x |
| 256 searches from real sessions, median | 25.3 ms | 6.8 ms | 3.7x |
| the same, 90th percentile | 37.2 ms | 13.0 ms | 2.9x |
| 224 SQL queries from real sessions, median | 99.9 ms | 30.1 ms | 3.3x |
| the same, 90th percentile | 198 ms | 72.6 ms | 2.7x |
| whole index from scratch | 28.1 s | 12.7 s | 2.2x |
| private memory of an MCP server | 28.6 MB | 4.7 MB | |

An agent's turn takes many seconds, so most of this does not show in it. What does: right after a shell command, when
the whole zsh history is read again, and in opencode, which stands still while the TypeScript plugin works.

## What the tools leave out

An answer says when something was left out:

- what the calling session still has in its context: its turns since its last compaction (`skippedOwn`).
  `includeCurrentSession: true` brings them back
- turns that ran right after a safeguards flag, up to the user's next message: they get the session that reads
  them flagged too (`skippedFlagged`). `includeFlagged: true` brings them back

The TypeScript version does the same. All numbers and comparisons here are about its state of 2026-12-29,
[`cf4beb7`](https://github.com/sophronesis/opencode-tardigrade/commit/cf4beb7).

## Where the time went

Because of the language: no runtime to start, JSON lines read without building objects, LIKE over all
turns with AVX2 (`func.rs`, falls back to plain code), credential rules on several cores and only for commands
not seen before.

Because of the design, and just as possible in TypeScript:

- the logs are looked at without a lock, and without a change nothing is written. The TypeScript version
  takes the write lock and writes `last_sync_ms` on every call
- the connection stays open and the bookkeeping stays in memory, read again when `PRAGMA data_version` moves
- the index is read through `mmap`
- searches walk the hits in the order of the FTS5 rank and stop at the limit

A full build is only 2x faster: most of it is SQLite writing its full-text index, the same C code in both.

## Install

```sh
bin/install          # builds, puts the binary at ~/.local/bin/tardigrade. SQLite is compiled in, the first time takes minutes
```

Needs a current stable Rust and a C compiler. Built and tested on x86-64 Linux only.

Not started straight from `target/`, so that a build does not change what new sessions run. On NixOS it also keeps
the glibc the binary is linked against from the garbage collector.

**Claude Code**: `claude mcp add --scope user tardigrade -- ~/.local/bin/tardigrade mcp` (`claude mcp remove
tardigrade -s user` first if the TypeScript server is registered).

**opencode** (2.4 or later): the `opencode/` folder as a plugin, instead of the TypeScript one.

```json
"plugins": [{ "package": "/path/to/tardigrade-rs/opencode", "options": {} }]
```

A plugin has to be JavaScript. This one registers the tools and the system block and starts the binary for every
call: some 10 ms with the catch-up, 80 ms after a zsh command. opencode goes on meanwhile. Options: `command`
(another path of the binary), `injectPrompt` (false = no system block).

## Use

```sh
tardigrade mcp                                          # MCP server on stdin/stdout
tardigrade sync
tardigrade search '{"query":"hydrascale AND dns"}'      # also: list, read, query
cargo test
```

The `TARDIGRADE_*` variables are the ones of the TypeScript version (INSTALL.md, section 4). Every command
syncs first, so a dry run needs `TARDIGRADE_INDEX_DB` on a copy.

A call waits at most 1.5 s for a long backlog (the first run ever), then it answers from what is indexed so far
and says so in `syncWarning`. The TypeScript version waits until it is done.

## Only in the TypeScript version

- turning the zsh source on and off (`bin/tardigrade-shell`). Once it is on, this version keeps it current
- migrations: an index from before schema v5, or from a later one, is refused and left alone

## Checking it against the TypeScript version

The scripts print counts and times, never the content of a session. They look for the TypeScript version in
`~/projects/opencode-tardigrade`, the first lines of each say how to name another place.

```sh
bun compare/index.ts a.sqlite b.sqlite        # two indexes over the same logs, table by table
bun compare/replay.ts index.sqlite calls.jsonl   # the same tool calls on both: answers and times
bun compare/redact.ts 100000 1 [history file]    # the credential rules on made-up and real commands
bun compare/plugin.ts copy.sqlite calls.jsonl    # both opencode plugins: tools, system block, answers
bun compare/grow.ts new-dir 1 200                # 200 random steps of growing, cut, moved and deleted logs, seed 1
bun compare/bench.ts new-dir 3 calls.jsonl       # how long both take, 3 rounds. The calls are optional
```

State on 2026-12-29: a full build equal in every row and column, 644 real calls with equal answers (with and
without a calling session, through the server and through the plugin), 820,000 made-up and 60,594 real commands
redacted the same, 32 x 200 random steps with equal indexes after every one.

Known difference: a session of which only the prompts are left (from `history.jsonl`) gives them up for its
transcript, should that turn up. The TypeScript version drops them as soon as the file exists, this one when there is a
whole line to take their place.

**The credential rules exist twice** (`src/sources/redact.rs` and `src/redact.ts`). Both versions may mirror
the same history into the same index, so a rule changes in both, and `compare/redact.ts` has to say 0 different.

## Source

| file | what it does |
|---|---|
| `main.rs`, `mcp.rs` | CLI, MCP server |
| `indexer.rs`, `scan.rs`, `store.rs` | sync: look at the logs, copy what is new, write the index |
| `sources/` | opencode, Claude Code transcripts and history, claude.ai exports, memories, zsh history, credential rules |
| `tools.rs`, `func.rs` | the four tools, SQL functions for them |
| `flagged.rs`, `caller.rs` | turns after a safeguards flag, which session is asking |
| `js.rs`, `util.rs` | what has to come out as in JavaScript: JSON, UTF-16 lengths, dates, `Bun.hash` |
| `assets/` | tool descriptions and server instructions, exported from the TypeScript server |
| `opencode/` | the opencode plugin. A running opencode loads it again when the file changes |
