//! stdio MCP server: newline-delimited JSON-RPC 2.0 on stdin/stdout, diagnostics on stderr.
//!
//! Every tool call catches up with the logs first. Calls run side by side (Claude Code sends several at once); those
//! that arrive while a sync is running share the next one.

use crate::caller;
use crate::indexer::{Index, Synced};
use crate::js::{self, Obj, Raw};
use crate::opts::Opts;
use crate::store::Res;
use crate::tools::{self, Reader};
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// how long a call waits for a long backlog before it answers from what is indexed so far
const PATIENCE: Duration = Duration::from_millis(1_500);

struct Server {
    path: String,
    index: Mutex<Option<Index>>,
    /// syncs begun, counted while holding `index`
    begun: AtomicU64,
    /// the last sync reached the end of the logs
    current: AtomicBool,
    /// why the last sync failed
    failure: Mutex<Option<String>>,
    readers: Mutex<Vec<Reader>>,
    leaving: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Server {
    /// one slice; None when it failed
    fn sync(&self, index: &mut Option<Index>) -> Option<Synced> {
        self.begun.fetch_add(1, SeqCst);
        let r = (|| -> Res<Synced> {
            if index.is_none() {
                *index = Some(Index::open(Opts::from_env())?);
            }
            index.as_mut().map_or_else(|| Err("no index".into()), Index::sync)
        })();
        self.current.store(r.as_ref().is_ok_and(|r| r.done), SeqCst);
        *lock(&self.failure) = r.as_ref().err().map(|e| e.to_string());
        r.inspect_err(|e| eprintln!("[tardigrade] sync failed: {e}")).ok()
    }

    /// everything that was in the logs when this was called is indexed when it returns, unless that takes too long
    fn catch_up(&self) {
        let before = self.begun.load(SeqCst);
        let start = Instant::now();
        let mut index = lock(&self.index);
        // a sync that began after this call did has seen all of it
        while self.begun.load(SeqCst) == before || !self.current.load(SeqCst) {
            if self.sync(&mut index).is_none_or(|r| r.done) || start.elapsed() > PATIENCE {
                break;
            }
        }
    }

    /// after a start or a long break, without a caller waiting
    fn backlog(&self) {
        while !self.leaving.load(SeqCst) && self.sync(&mut lock(&self.index)).is_some_and(|r| !r.done) {
            // let a call have the lock
            std::thread::sleep(Duration::from_millis(2));
        }
        self.checkpoint();
    }

    fn checkpoint(&self) {
        if let Ok(mut index) = self.index.try_lock()
            && let Some(Err(e)) = index.as_mut().map(Index::checkpoint)
        {
            eprintln!("[tardigrade] checkpoint failed: {e}");
        }
    }

    fn call(&self, tool: &str, input: Raw) -> Result<Vec<u8>, String> {
        self.catch_up();
        // looked up per call: /clear or a resume can change the session under a running server
        let caller = caller::detect();
        let reader = lock(&self.readers).pop();
        let mut reader = match reader {
            Some(r) => r,
            None => Reader::open(&self.path).map_err(|e| e.to_string())?,
        };
        let out = reader.call(tool, input, caller.session.as_deref()).map_err(|e| e.0);
        lock(&self.readers).push(reader);
        let mut out = out?;
        let warning = match &*lock(&self.failure) {
            Some(e) => format!("index may be stale: {e}"),
            None if !self.current.load(SeqCst) => "still catching up with the logs, sessions may be missing".into(),
            None => return Ok(out),
        };
        out.pop();
        out.extend_from_slice(b",\"syncWarning\":");
        js::quote(&warning, &mut out);
        out.push(b'}');
        Ok(out)
    }
}

fn send(id: Option<Raw>, key: &str, write: impl FnOnce(&mut Vec<u8>)) {
    let mut line = Vec::with_capacity(4096);
    let mut o = Obj::new(&mut line);
    o.str("jsonrpc", "2.0");
    match id {
        Some(id) => id.stringify(o.key("id")),
        None => o.opt("id", None),
    }
    write(o.key(key));
    o.end();
    line.push(b'\n');
    let mut out = std::io::stdout().lock();
    // a client that went away is noticed at the end of stdin
    let _ = out.write_all(&line).and_then(|()| out.flush());
}

fn fail(id: Option<Raw>, code: i64, message: &str) {
    send(id, "error", |out| {
        let mut o = Obj::new(out);
        o.int("code", code);
        o.str("message", message);
        o.end();
    });
}

fn initialize(params: Option<Raw>, out: &mut Vec<u8>) {
    let mut o = Obj::new(out);
    o.str("protocolVersion", params.and_then(|p| p.text("protocolVersion")).as_deref().unwrap_or("2025-06-18"));
    o.key("capabilities").extend_from_slice(br#"{"tools":{}}"#);
    let mut s = Obj::new(o.key("serverInfo"));
    s.str("name", "tardigrade");
    s.str("version", env!("CARGO_PKG_VERSION"));
    s.end();
    o.str("instructions", tools::INSTRUCTIONS.trim_end());
    o.end();
}

fn answer(server: &Server, line: &[u8]) {
    let Some([id, method, params]) = js::parse_fields(line, ["id", "method", "params"]) else { return };
    // without an id it is a notification (initialized, cancelled, ...) and gets no answer
    let Some(id) = id.filter(|id| !id.is_null()) else { return };
    let [name, arguments] = params.map_or([None; 2], |p| p.fields(["name", "arguments"]));
    match method.and_then(Raw::str).as_deref() {
        Some("initialize") => send(Some(id), "result", |out| initialize(params, out)),
        Some("ping") => send(Some(id), "result", |out| out.extend_from_slice(b"{}")),
        Some("tools/list") => send(Some(id), "result", |out| {
            out.extend_from_slice(b"{\"tools\":");
            out.extend_from_slice(tools::specs().as_bytes());
            out.push(b'}');
        }),
        Some("tools/call") => {
            let name = name.and_then(Raw::str).unwrap_or("undefined".into());
            if !["sessions_list", "sessions_search", "sessions_read", "sessions_query"].contains(&&*name) {
                return fail(Some(id), -32602, &format!("unknown tool: {name}"));
            }
            let empty = js::parse(b"{}");
            let result = arguments.filter(|a| !a.is_null()).or(empty).map_or(Err(String::new()), |input| server.call(&name, input));
            send(Some(id), "result", |out| {
                let mut o = Obj::new(out);
                let content = o.key("content");
                content.extend_from_slice(b"[{\"type\":\"text\",\"text\":");
                match &result {
                    Ok(json) => js::quote(&String::from_utf8_lossy(json), content),
                    Err(e) => js::quote(&format!("Error: {e}"), content),
                }
                content.extend_from_slice(b"}]");
                if result.is_err() {
                    o.bool("isError", true);
                }
                o.end();
            });
            server.checkpoint();
        }
        m => fail(Some(id), -32601, &format!("method not found: {}", m.unwrap_or("undefined"))),
    }
}

pub fn serve() {
    let server = Server {
        path: Opts::from_env().index_db,
        index: Mutex::new(None),
        begun: AtomicU64::new(0),
        current: AtomicBool::new(false),
        failure: Mutex::new(None),
        readers: Mutex::new(Vec::new()),
        leaving: AtomicBool::new(false),
    };
    // the scope ends when stdin does and every call in flight has its answer
    std::thread::scope(|s| {
        let server = &server;
        s.spawn(|| server.backlog());
        for line in std::io::stdin().lock().split(b'\n') {
            let Ok(line) = line else { break };
            let Some(message) = js::parse(&line) else {
                if !js::blank(&String::from_utf8_lossy(&line)) {
                    fail(None, -32700, "parse error");
                }
                continue;
            };
            if message.text("method").as_deref() == Some("tools/call") {
                s.spawn(move || answer(server, &line));
            } else {
                answer(server, &line);
            }
        }
        server.leaving.store(true, SeqCst);
    });
}
