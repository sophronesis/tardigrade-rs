//! opencode: tails opencode.db (read-only) past per-session message seqs. Assistant content comes in two shapes:
//! inline in session_message.data.content (older rows) and in session_part rows (since late 2026-11).

use super::{json, text_of, visible};
use crate::js::{self, Raw};
use crate::opts::Opts;
use crate::store::{Meta, Res, Turn, Writer};
use crate::util::{exists, now_ms, stamp_of};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

/// an unfinished assistant message in a session touched this recently is still streaming
const STREAMING_GRACE_MS: f64 = 600_000.0;

/// size and mtime of opencode.db and its write-ahead log: every commit shows in one of them
pub type Stamps = [Option<String>; 2];

pub fn stamps(db: &str) -> Stamps {
    [db.to_owned(), format!("{db}-wal")].map(|p| stamp_ns(&p))
}

/// finer than the stamps in the index: two commits can fall into one millisecond
fn stamp_ns(path: &str) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    stamp_of(path).map(|_| format!("{}:{}:{}:{}", m.ino(), m.size(), m.mtime(), m.mtime_nsec()))
}

struct Item {
    role: &'static str,
    kind: &'static str,
    tool: Option<String>,
    content: String,
    model: Option<String>,
}

fn item(role: &'static str, kind: &'static str, content: String) -> Item {
    Item { role, kind, tool: None, content, model: None }
}

fn render_tool(name: Option<&str>, state: Option<Raw>) -> String {
    let [input, status, error, content] = state.map_or([None; 4], |s| s.fields(["input", "status", "error", "content"]));
    let mut out = format!("[{}] {}", name.unwrap_or("tool"), json(input));
    if let Some(s) = status.and_then(Raw::str).filter(|s| !s.is_empty() && s != "completed") {
        out += &format!("\nstatus: {s}");
    }
    if let Some(e) = error.filter(|e| e.truthy()) {
        out += &format!("\nerror: {}", error_text(e));
    }
    let text = text_of(content);
    if !text.is_empty() {
        out += "\n--- output ---\n";
        out += &text;
    }
    out
}

fn error_text(e: Raw) -> String {
    e.str().or_else(|| e.text("message")).map_or_else(|| e.to_json(), |s| s.into_owned())
}

fn assistant_item(raw: Raw) -> Option<Item> {
    let [kind, text, name, state] = raw.fields(["type", "text", "name", "state"]);
    match &*kind?.str()? {
        "text" => Some(item("assistant", "text", visible(text)?)),
        "reasoning" => Some(item("assistant", "reasoning", visible(text)?)),
        "tool" => {
            let name = name.and_then(Raw::str).map(|s| s.into_owned());
            Some(Item { content: render_tool(name.as_deref(), state), tool: name, ..item("assistant", "tool", String::new()) })
        }
        _ => None,
    }
}

fn file_names(files: Option<Raw>) -> String {
    let names: Vec<String> = files
        .into_iter()
        .flat_map(Raw::items)
        .filter_map(|f| f.fields(["name", "filename", "path", "uri", "url"]).into_iter().flatten().find(|v| !v.is_null())?.str().map(|s| s.into_owned()))
        .collect();
    if names.is_empty() { String::new() } else { format!("\n[attached: {}]", names.join(", ")) }
}

/// opencode model ref as "providerID/id" (or the bare id when providerID is missing)
fn model_name(m: Option<Raw>) -> Option<String> {
    let [id, provider] = m?.fields(["id", "providerID"]);
    let id = id?.str().filter(|s| !s.is_empty())?;
    Some(match provider.and_then(Raw::str).filter(|s| !s.is_empty()) {
        Some(p) => format!("{p}/{id}"),
        None => id.into_owned(),
    })
}

/// session_message row (+ its parts) -> turns; None while the message is still streaming
fn message_items(kind: &str, data: Option<Raw>, parts: impl FnOnce() -> Res<Vec<Vec<u8>>>, maybe_streaming: bool) -> Res<Option<Vec<Item>>> {
    let [text, files, time, content, model, error, summary] = data.map_or([None; 7], |d| d.fields(["text", "files", "time", "content", "model", "error", "summary"]));
    let mut out = Vec::new();
    match kind {
        "user" => {
            let text = text.and_then(Raw::str).unwrap_or_default().into_owned() + &file_names(files);
            if !js::blank(&text) {
                out.push(item("user", "text", text));
            }
        }
        "assistant" => {
            // unfinished: still streaming, unless the session moved on long ago (aborted or crashed turn)
            if !time.and_then(|t| t.get("completed")).is_some_and(Raw::truthy) && maybe_streaming {
                return Ok(None);
            }
            let model = model_name(model);
            let mut inline = content.into_iter().flat_map(Raw::items).peekable();
            if inline.peek().is_some() {
                out.extend(inline.filter_map(assistant_item));
            } else {
                for p in parts()? {
                    out.extend(js::parse(&p).and_then(assistant_item));
                }
            }
            if let Some(e) = error.filter(|e| e.truthy()) {
                out.push(item("assistant", "error", error_text(e)));
            }
            for i in &mut out {
                i.model = model.clone();
            }
        }
        // subagent and background results delivered into the session
        "synthetic" => out.extend(visible(text).map(|t| item("system", "synthetic", t))),
        "compaction" => out.extend(visible(summary).map(|t| item("system", "compaction", t))),
        // system (tool-catalog notices), idle, agent-switched, model-switched: bookkeeping, not conversation
        _ => {}
    }
    Ok(Some(out))
}

/// sessions written, and whether nothing is left to pick up later without a change in the database
pub fn sync(w: &mut Writer, o: &Opts) -> Res<(usize, bool)> {
    if !exists(&o.source_db) {
        return Ok((0, true));
    }
    let src = Connection::open_with_flags(&o.source_db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    src.busy_timeout(std::time::Duration::from_secs(5))?;
    let now = now_ms();
    struct Candidate {
        id: String,
        parent: Option<String>,
        directory: String,
        title: Option<String>,
        agent: Option<String>,
        created: f64,
        updated: f64,
        max_seq: Option<i64>,
    }
    // every session with the last message seq opencode holds for it (index-only on session_message(session_id, seq))
    let candidates: Vec<Candidate> = src
        .prepare(
            "SELECT s.id, s.parent_id, s.directory, s.title, s.agent, s.time_created, s.time_updated,
               (SELECT MAX(seq) FROM session_message m WHERE m.session_id = s.id)
             FROM session_v2 s ORDER BY s.time_created",
        )?
        .query_map([], |r| {
            Ok(Candidate {
                id: r.get(0)?,
                parent: r.get(1)?,
                directory: r.get(2)?,
                title: r.get(3)?,
                agent: r.get(4)?,
                created: r.get(5)?,
                updated: r.get(6)?,
                max_seq: r.get(7)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let mut msgs_after = src.prepare("SELECT id, type, seq, time_created, data FROM session_message WHERE session_id = ? AND seq > ? AND seq <= ? ORDER BY seq")?;
    let mut parts_of = src.prepare("SELECT data FROM session_part WHERE message_id = ? ORDER BY ordinal")?;
    let (mut sessions, mut settled) = (0, true);
    for c in candidates {
        let Some(max_seq) = c.max_seq else { continue };
        if c.agent.as_ref().is_some_and(|a| o.exclude_agents.iter().any(|p| a.starts_with(p.as_str()))) {
            continue;
        }
        let mark: i64 = w.db.prepare_cached("SELECT msg_seq FROM watermarks WHERE session_id = ?")?.query_row([&c.id], |r| r.get(0)).optional()?.unwrap_or(-1);
        if max_seq <= mark {
            continue;
        }
        let recent = now - c.updated < STREAMING_GRACE_MS;
        let mut s = w.session(Meta {
            id: &c.id,
            source: "opencode",
            ts: c.created,
            updated_ts: c.updated,
            title: c.title,
            directory: c.directory,
            agent: c.agent,
            parent: c.parent,
        })?;
        let mut new_mark = mark;
        let mut rows = msgs_after.query(params![c.id, mark, max_seq])?;
        while let Some(r) = rows.next()? {
            let (id, kind, seq): (String, String, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
            let data = js::parse(r.get_ref(4)?.as_bytes()?);
            let parts = || -> Res<Vec<Vec<u8>>> { Ok(parts_of.query_map([&id], |p| Ok(p.get_ref(0)?.as_bytes()?.to_vec()))?.collect::<Result<_, _>>()?) };
            let Some(items) = message_items(&kind, data, parts, seq == max_seq || recent)? else {
                // still streaming. The last message stays that until the database changes, one in front of others only
                // until it was left alone long enough
                settled &= seq == max_seq;
                break;
            };
            let ts = match data.and_then(|d| d.get("time")).and_then(|t| t.get("created")).and_then(Raw::num) {
                Some(t) => t,
                None => r.get(3)?,
            };
            for i in items {
                s.add(Turn { pos: seq, msg_id: id.clone(), ts, role: i.role, kind: i.kind, tool: i.tool, call_id: None, content: i.content, model: i.model });
            }
            new_mark = seq;
        }
        if new_mark == mark {
            continue;
        }
        // user and compaction turns of this slice get their model once the reply lands; fill in what is known now
        s.flush(w)?;
        fill_models(w.db, &c.id)?;
        fill_from_selection(w.db, &src, &c.id)?;
        s.save(w)?;
        w.db.prepare_cached("INSERT INTO watermarks (session_id, msg_seq) VALUES (?, ?) ON CONFLICT(session_id) DO UPDATE SET msg_seq = excluded.msg_seq")?
            .execute(params![c.id, new_mark])?;
        sessions += 1;
    }
    Ok((sessions, settled))
}

/// Session::fill_models for a session where only some of the older turns may have a model
fn fill_models(idx: &Connection, session: &str) -> Res<()> {
    let rows: Vec<(i64, Option<String>)> = idx
        .prepare_cached("SELECT id, model FROM turns WHERE session_id = ? ORDER BY seq")?
        .query_map([session], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut next = vec![None; rows.len()];
    let mut last = None;
    for (i, (_, m)) in rows.iter().enumerate().rev() {
        last = m.as_ref().or(last);
        next[i] = last;
    }
    let mut prev: Option<&String> = None;
    let mut upd = idx.prepare_cached("UPDATE turns SET model = ? WHERE id = ? AND model IS NULL")?;
    for ((id, m), next) in rows.iter().zip(next) {
        if m.is_none()
            && let Some(v) = next.or(prev)
        {
            upd.execute(params![v, id])?;
        }
        prev = m.as_ref().or(next).or(prev);
    }
    Ok(())
}

/// last resort for a session whose replies never recorded a model: opencode's model-switched history, else
/// session_v2.model (exact only when it was never switched)
fn fill_from_selection(idx: &Connection, src: &Connection, session: &str) -> Res<()> {
    let left: Vec<(i64, f64)> = idx
        .prepare_cached("SELECT id, ts FROM turns WHERE session_id = ? AND model IS NULL ORDER BY seq")?
        .query_map([session], |r| Ok((r.get(0)?, crate::store::get_ms(r, 1)?.0)))?
        .collect::<Result<_, _>>()?;
    if left.is_empty() {
        return Ok(());
    }
    struct Switch {
        ts: f64,
        model: String,
        previous: Option<String>,
    }
    let mut switches = Vec::new();
    let mut q = src.prepare("SELECT time_created, data FROM session_message WHERE session_id = ? AND type = 'model-switched' ORDER BY seq")?;
    let mut rows = q.query([session])?;
    while let Some(r) = rows.next()? {
        let [time, model, previous] = js::parse_fields(r.get_ref(1)?.as_bytes()?, ["time", "model", "previous"]).unwrap_or([None; 3]);
        if let Some(model) = model_name(model) {
            let ts = match time.and_then(|t| t.get("created")).and_then(Raw::num) {
                Some(t) => t,
                None => r.get(0)?,
            };
            switches.push(Switch { ts, model, previous: model_name(previous) });
        }
    }
    let selected = if switches.is_empty() {
        let raw: Option<String> = src.query_row("SELECT model FROM session_v2 WHERE id = ?", [session], |r| r.get(0)).unwrap_or(None);
        raw.and_then(|m| model_name(js::parse(m.as_bytes())))
    } else {
        None
    };
    let mut upd = idx.prepare_cached("UPDATE turns SET model = ? WHERE id = ? AND model IS NULL")?;
    for (id, ts) in left {
        let at = switches.iter().take_while(|s| s.ts <= ts).last().map(|s| &s.model);
        if let Some(m) = at.or_else(|| switches.first().and_then(|s| s.previous.as_ref())).or(selected.as_ref()) {
            upd.execute(params![m, id])?;
        }
    }
    Ok(())
}
