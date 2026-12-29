//! Claude Code: tails the JSONL transcripts in ~/.claude/projects (plus archive copies from backups) past
//! per-session byte offsets.
//!
//!   <project>/<session-uuid>.jsonl                           main session
//!   <project>/<session-uuid>/subagents/agent-<id>.jsonl      subagent -> child session
//!   <project>/<session-uuid>/subagents/agent-<id>.meta.json  {agentType, description}
//!
//! Indexed: user text, assistant text/thinking/tool_use (tool_result output is appended to its tool_use turn),
//! compact summaries. Skipped: isMeta lines, attachments and the other bookkeeping record types.
//!
//! ~/.claude/history.jsonl (every prompt typed, kept far longer than the transcripts) fills in sessions whose
//! transcript is gone: user turns only, agent "prompt-history", replaced by the real transcript if one turns up.

use super::{json, result_text, text_of, visible};
use crate::indexer::{Index, Look, Metas, Step};
use crate::js::{self, Raw};
use crate::opts::Opts;
use crate::scan::Transcript;
use crate::store::{Meta, Res, Turn, Writer};
use crate::util::{par_map, parse_iso};
use memchr::{memchr, memmem, memrchr};
use rusqlite::OptionalExtension;
use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::FileExt;

/// transcripts are read in pieces of at least this; a single line can be many MB
const CHUNK: i64 = 8 << 20;
/// per sync call, so a first backfill never holds the write lock for long
const SLICE: i64 = 32 << 20;
/// below this much new text threads cost more than they save
const PARALLEL_FROM: i64 = 1 << 20;

/// whole lines from `offset`, about `max` bytes of them (always at least one line); empty when there is none yet
fn read_lines(path: &str, offset: i64, size: i64, max: i64) -> std::io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut want = (size - offset).min(CHUNK.max(max));
    loop {
        let mut buf = vec![0; want as usize];
        let mut n = 0;
        while n < buf.len() {
            match file.read_at(&mut buf[n..], offset as u64 + n as u64)? {
                0 => break,
                k => n += k,
            }
        }
        match memrchr(b'\n', &buf[..n]) {
            Some(last) => {
                buf.truncate(last + 1);
                return Ok(buf);
            }
            // no complete line: a partial write at the end of the file, or one huge line
            None if offset + n as i64 >= size => return Ok(Vec::new()),
            None => want = (size - offset).min(want * 2),
        }
    }
}

struct Job<'a> {
    file: &'a Transcript,
    offset: i64,
    text: Vec<u8>,
}

enum Op {
    Turn(Turn),
    /// a tool's output: goes to the turn of its call, or becomes `Turn` when that is not indexed
    Output {
        call: Option<String>,
        text: String,
        or: Turn,
    },
}

#[derive(Default)]
struct Parsed {
    ops: Vec<Op>,
    title: Option<String>,
    /// time and cwd of the first record that made it in
    first: Option<(f64, String)>,
}

pub fn sync(w: &mut Writer, offsets: &mut HashMap<String, i64>, files: &[Transcript], source: &'static str) -> Res<Step> {
    let mut out = Step { sessions: 0, done: true };
    let (mut jobs, mut bytes) = (Vec::new(), 0);
    for file in files {
        let size = file.size as i64;
        let offset = offsets.get(&file.session).copied().unwrap_or(0);
        // equal: caught up. smaller: an older copy of an indexed session (live one deleted, archive left)
        if size <= offset {
            continue;
        }
        if bytes >= SLICE {
            out.done = false;
            break;
        }
        let Ok(text) = read_lines(&file.path, offset, size, SLICE - bytes) else { continue };
        if text.is_empty() {
            continue;
        }
        bytes += text.len() as i64;
        out.done &= offset + text.len() as i64 >= size;
        jobs.push(Job { file, offset, text });
    }
    let threads = if bytes < PARALLEL_FROM { 1 } else { std::thread::available_parallelism().map_or(4, |n| n.get().min(8)) };
    let parsed = par_map(threads, &jobs, |j| parse(j));
    for (job, p) in jobs.iter().zip(parsed) {
        out.sessions += usize::from(apply(w, job, p, source)?);
        Index::set_offset(w.db, offsets, job.file, job.offset + job.text.len() as i64)?;
    }
    Ok(out)
}

fn apply(w: &mut Writer, job: &Job, p: Parsed, source: &'static str) -> Res<bool> {
    let f = job.file;
    if job.offset == 0 && w.db.prepare_cached("SELECT 1 FROM history_sessions WHERE session_id = ?")?.exists([&f.session])? {
        // the real transcript beats the prompts-only stand-in
        w.drop_session(&f.session)?;
        w.db.execute("DELETE FROM history_sessions WHERE session_id = ?", [&f.session])?;
    }
    let meta = f.parent.as_ref().and_then(|_| std::fs::read(format!("{}.meta.json", f.path.strip_suffix(".jsonl")?)).ok());
    let [agent, title] =
        meta.as_deref().and_then(|m| js::parse_fields(m, ["agentType", "description"])).map_or([None, None], |f| f.map(|v| v.and_then(Raw::str).map(|s| s.into_owned())));
    let meta = |ts, title, directory| Meta { id: &f.session, source, ts, updated_ts: ts, title, directory, agent, parent: f.parent.clone() };
    let Some((ts, cwd)) = p.first else {
        // title-only chunk for a session indexed earlier
        if p.title.is_some() {
            w.session(meta(f.mtime, p.title, String::new()))?.save(w)?;
        }
        return Ok(false);
    };
    let mut s = w.session(meta(ts, title, cwd))?;
    for op in p.ops {
        match op {
            Op::Turn(t) => s.add(t),
            Op::Output { call, text, or } => {
                let merged = match &call {
                    Some(c) => s.merge_output(w, c, &text)?,
                    None => false,
                };
                if !merged {
                    s.add(Turn { content: format!("[result]\n{text}"), ..or });
                }
            }
        }
    }
    s.set_title(p.title);
    s.fill_models(w)?;
    s.save(w)
}

fn parse(job: &Job) -> Parsed {
    let mut out = Parsed::default();
    let mut at = 0;
    while let Some(len) = memchr(b'\n', &job.text[at..]) {
        let line = &job.text[at..at + len];
        if interesting(line) {
            record(line, job.offset + at as i64, job.file, &mut out);
        }
        at += len + 1;
    }
    out
}

/// cheap filter in front of the parser; the real check is on the parsed top-level type
fn interesting(line: &[u8]) -> bool {
    const KEY: &[u8] = b"\"type\":\"";
    memmem::find_iter(line, KEY).any(|i| {
        let rest = &line[i + KEY.len()..];
        [&b"user\""[..], b"assistant\"", b"custom-title\"", b"ai-title\""].iter().any(|t| rest.starts_with(t))
    })
}

fn record(line: &[u8], pos: i64, f: &Transcript, out: &mut Parsed) {
    let Some([kind, custom, ai, is_meta, sidechain, timestamp, uuid, message, compact, cwd, api_error, error]) = js::parse_fields(
        line,
        ["type", "customTitle", "aiTitle", "isMeta", "isSidechain", "timestamp", "uuid", "message", "isCompactSummary", "cwd", "isApiErrorMessage", "error"],
    ) else {
        return;
    };
    let yes = |v: Option<Raw>| v.is_some_and(Raw::truthy);
    let kind = kind.and_then(Raw::str).unwrap_or_default();
    match &*kind {
        "custom-title" => {
            return if let Some(t) = custom.and_then(Raw::str) {
                out.title = Some(t.into_owned())
            };
        }
        "ai-title" => {
            return if let (None, Some(t)) = (&out.title, ai.and_then(Raw::str)) {
                out.title = Some(t.into_owned())
            };
        }
        "user" | "assistant" => {}
        _ => return,
    }
    // old Claude Code versions logged subagent turns inline; they live in subagents/ now
    if yes(is_meta) || yes(sidechain) && f.parent.is_none() {
        return;
    }
    let ts = timestamp.and_then(Raw::str).and_then(|t| parse_iso(&t)).filter(|t| *t != 0.0).unwrap_or(f.mtime);
    let msg_id = uuid.and_then(Raw::str).map_or_else(|| pos.to_string(), |s| s.into_owned());
    let [content, model] = message.map_or([None; 2], |m| m.fields(["content", "model"]));
    let turn = |role, kind, content| Turn { pos, msg_id: msg_id.clone(), ts, role, kind, tool: None, call_id: None, content, model: None };
    let first = &mut out.first;
    let mut push = |op| {
        first.get_or_insert_with(|| (ts, cwd.and_then(Raw::str).map(|s| s.into_owned()).unwrap_or_default()));
        out.ops.push(op);
    };

    if kind == "user" {
        if yes(compact) {
            let text = text_of(content);
            if !js::blank(&text) {
                push(Op::Turn(turn("system", "compaction", text)));
            }
            return;
        }
        if let Some(text) = content.and_then(Raw::str) {
            if !js::blank(&text) {
                push(Op::Turn(turn("user", "text", text.into_owned())));
            }
            return;
        }
        let mut texts: Vec<String> = Vec::new();
        for b in content.into_iter().flat_map(Raw::items) {
            let [kind, text, result, is_error, call] = b.fields(["type", "text", "content", "is_error", "tool_use_id"]);
            let Some(kind) = kind.and_then(Raw::str) else { continue };
            if kind.ends_with("tool_result") && (kind == "tool_result" || kind.ends_with("_tool_result")) {
                let call = call.and_then(Raw::str).map(|s| s.into_owned());
                let or = Turn { call_id: call.clone(), ..turn("tool", "tool", String::new()) };
                push(Op::Output { call, text: result_text(result, is_error), or });
            } else if let ("text", Some(t)) = (&*kind, text.and_then(Raw::str)) {
                texts.push(t.into_owned());
            } else {
                texts.push(format!("[{kind}]"));
            }
        }
        let text = texts.join("\n");
        if !js::blank(&text) {
            push(Op::Turn(turn("user", "text", text)));
        }
        return;
    }

    // assistant: Claude Code writes one content block per line. message.model is the model that served the reply
    // (unlike requestedModel, when a router sent it elsewhere); "<synthetic>" is a local placeholder, not a model
    let model = model.and_then(Raw::str).filter(|m| !m.is_empty() && m != "<synthetic>").map(|m| m.into_owned());
    let turn = |kind, content| Turn { model: model.clone(), ..turn("assistant", kind, content) };
    let Some(content) = content.filter(|c| c.is_array()) else { return };
    for b in content.items() {
        let [kind, text, thinking, name, id, input] = b.fields(["type", "text", "thinking", "name", "id", "input"]);
        match kind.and_then(Raw::str).as_deref() {
            Some("text") => {
                if let Some(t) = visible(text) {
                    push(Op::Turn(turn("text", t)));
                }
            }
            Some("thinking") => {
                if let Some(t) = visible(thinking) {
                    push(Op::Turn(turn("reasoning", t)));
                }
            }
            Some("tool_use" | "server_tool_use") => {
                let name = name.and_then(Raw::str).map_or_else(|| "tool".into(), |s| s.into_owned());
                let content = format!("[{name}] {}", json(input));
                push(Op::Turn(Turn { tool: Some(name), call_id: id.and_then(Raw::str).map(|s| s.into_owned()), ..turn("tool", content) }));
            }
            _ => {}
        }
    }
    if yes(api_error) || yes(error) {
        let mut text = text_of(Some(content));
        if text.is_empty() {
            text = json(error);
        }
        push(Op::Turn(turn("error", text)));
    }
}

// --- prompt history ------------------------------------------------------

fn history_key(o: &Opts) -> String {
    format!("history_offset:{}", o.claude_history)
}

pub fn history_pending(o: &Opts, now: &Look, meta: &Metas) -> bool {
    now.history.is_some_and(|size| size as i64 != meta.num(&history_key(o)))
}

/// prompts of sessions that have no transcript anywhere; run after the transcripts caught up
pub fn sync_history(w: &mut Writer, o: &Opts, now: &Look, meta: &mut Metas) -> Res<usize> {
    let key = history_key(o);
    let Some(size) = now.history.map(|s| s as i64) else { return Ok(0) };
    let mut offset = meta.num(&key);
    if size == offset {
        return Ok(0);
    }
    if size < offset {
        offset = 0; // rotated: read it again, rows are deduped by msg_id below
    }
    let text = read_lines(&o.claude_history, offset, size, size - offset)?;
    if text.is_empty() {
        return Ok(0);
    }
    struct Prompt {
        pos: i64,
        ts: f64,
        content: String,
        project: String,
    }
    let (mut order, mut by_session): (Vec<String>, HashMap<String, Vec<Prompt>>) = Default::default();
    let mut at = 0;
    while let Some(len) = memchr(b'\n', &text[at..]) {
        let pos = offset + at as i64;
        let line = &text[at..at + len];
        at += len + 1;
        let Some([sid, display, pasted, ts, project]) = js::parse_fields(line, ["sessionId", "display", "pastedContents", "timestamp", "project"]) else { continue };
        let (Some(sid), Some(display)) = (sid.and_then(Raw::str), display.and_then(Raw::str)) else { continue };
        let mut content = display.into_owned();
        for (_, v) in pasted.map(Raw::entries).unwrap_or_default() {
            let [kind, text] = v.fields(["type", "content"]);
            let kind = kind.and_then(Raw::str);
            match (kind.as_deref(), text.and_then(Raw::str)) {
                (Some("text"), Some(t)) => content += &format!("\n[pasted]\n{t}"),
                (k, _) => content += &format!("\n[pasted {}]", k.unwrap_or("content")),
            }
        }
        let p = Prompt { pos, ts: ts.and_then(Raw::num).unwrap_or(0.0), content, project: project.and_then(Raw::str).unwrap_or_default().into_owned() };
        let sid = sid.into_owned();
        by_session
            .entry(sid.clone())
            .or_insert_with(|| {
                order.push(sid);
                Vec::new()
            })
            .push(p);
    }
    let mut sessions = 0;
    for sid in order {
        let prompts = by_session.remove(&sid).unwrap_or_default();
        let has = |sql: &str| -> Res<bool> { Ok(w.db.prepare_cached(sql)?.exists([&sid])?) };
        // a transcript already covers it
        if has("SELECT 1 FROM sessions WHERE session_id = ?")? && !has("SELECT 1 FROM history_sessions WHERE session_id = ?")? {
            continue;
        }
        let ts = prompts[0].ts;
        let mut s = w.session(Meta {
            id: &sid,
            source: "archive",
            ts,
            updated_ts: ts,
            title: None,
            directory: prompts[0].project.clone(),
            agent: Some("prompt-history".into()),
            parent: None,
        })?;
        for p in prompts {
            let mut id = b"history:".to_vec();
            js::number(p.ts, &mut id);
            let msg_id = js::into_string(id);
            let seen = w.db.prepare_cached("SELECT 1 FROM turns WHERE session_id = ? AND msg_id = ?")?.query_row([&sid, &msg_id], |_| Ok(())).optional()?.is_some();
            if !seen && !s.waiting(&msg_id) && !js::blank(&p.content) {
                s.add(Turn { pos: p.pos, msg_id, ts: p.ts, role: "user", kind: "text", tool: None, call_id: None, content: p.content, model: None });
            }
        }
        if s.save(w)? {
            w.db.prepare_cached("INSERT OR IGNORE INTO history_sessions (session_id) VALUES (?)")?.execute([&sid])?;
            sessions += 1;
        }
    }
    meta.set(w.db, &key, &(offset + text.len() as i64).to_string())?;
    Ok(sessions)
}
