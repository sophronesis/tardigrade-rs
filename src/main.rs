//! Raw-log memory for coding agents: every opencode and Claude Code session on this machine in one FTS5 index.
//! The Rust version of opencode-tardigrade, on the same index file.

mod caller;
mod dev;
mod flagged;
mod func;
mod indexer;
mod js;
mod mcp;
mod opts;
mod scan;
mod sources;
mod store;
mod tools;
mod util;

use caller::Caller;
use indexer::Index;
use js::Obj;
use opts::Opts;
use std::io::Write;

const USAGE: &str = "usage: tardigrade <command> [--session <id> | --no-session] [json-input]

  mcp                        MCP server on stdin/stdout
  sync                       copy what is new in the logs into the index
  list|search|read|query     run a sessions_* tool, e.g. tardigrade search '{\"query\":\"hydrascale AND dns\"}'

The session that runs the command is left out from its last compaction on, like in the tools;
--session <id> names another one, --no-session turns that off. TARDIGRADE_* variables override the paths.";

fn main() {
    let (mut session, mut args) = (None, Vec::new());
    let mut argv = std::env::args().skip(1);
    while let Some(a) = argv.next() {
        match a.as_str() {
            "--session" => session = Some(argv.next()),
            "--no-session" => session = Some(None),
            _ => match a.strip_prefix("--session=") {
                Some(id) => session = Some(Some(id.to_owned())),
                None => args.push(a),
            },
        }
    }
    let result = match args.first().map(String::as_str) {
        Some("mcp") => {
            mcp::serve();
            Ok(())
        }
        Some("sync") => sync(true),
        Some("--version") => {
            println!("tardigrade {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("replay") => dev::replay(&Opts::from_env().index_db),
        Some("redact") => dev::redact(),
        Some(tool @ ("list" | "search" | "read" | "query")) => run(tool, args.get(1).map_or("{}", String::as_str), session),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn sync(verbose: bool) -> Result<(), String> {
    let run = || -> store::Res<()> {
        let mut index = Index::open(Opts::from_env())?;
        loop {
            let r = index.sync()?;
            if verbose {
                let mut line = Vec::new();
                let mut o = Obj::new(&mut line);
                o.int("sessions", r.sessions as i64);
                o.int("turns", r.turns as i64);
                o.int("ms", r.ms as i64);
                o.bool("done", r.done);
                o.end();
                println!("{}", String::from_utf8_lossy(&line));
            }
            index.checkpoint()?;
            if r.done {
                return Ok(());
            }
        }
    };
    run().map_err(|e| e.to_string())
}

fn run(tool: &str, input: &str, session: Option<Option<String>>) -> Result<(), String> {
    let input = js::parse(input.as_bytes()).filter(|i| i.is_object()).ok_or("the input has to be a JSON object")?;
    let caller = match session {
        None => caller::detect(),
        Some(session) => Caller { session: session.filter(|s| !s.is_empty()), via: "--session".into() },
    };
    if let Some(s) = &caller.session {
        eprintln!("[tardigrade] leaving out session {s} from its last compaction on ({})", caller.via);
    }
    sync(false)?;
    let mut reader = tools::Reader::open(&Opts::from_env().index_db).map_err(|e| e.to_string())?;
    let json = reader.call(&format!("sessions_{tool}"), input, caller.session.as_deref()).map_err(|e| e.0)?;
    let mut out = Vec::new();
    if let Some(json) = js::parse(&json) {
        js::pretty(json, 0, &mut out);
    }
    out.push(b'\n');
    // a closed pipe (head) is no error
    let _ = std::io::stdout().write_all(&out);
    Ok(())
}
