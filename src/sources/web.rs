//! claude.ai: the official data export (Settings -> Privacy -> Export data), unpacked into one directory per
//! export below the web dir:
//!
//!   <web dir>/<export date>/conversations.json   [{uuid, name, summary, created_at, chat_messages: [...]}]
//!
//! Exports are full snapshots, a newer one repeats everything: messages are known by their uuid and only new ones
//! are appended. (memories/*.json of the same exports is source "web-memory", see memory.rs)
//!
//! Indexed: human text and attachments, assistant text/thinking/tool_use (tool_result output appended to its call),
//! the summary. Edited and retried branches are all kept, in the order they were made.

use super::{json, result_text, visible};
use crate::indexer::{Look as Now, Metas};
use crate::js::{self, Raw, blank};
use crate::opts::Opts;
use crate::store::{Meta, Res, Session, Turn, Writer};
use crate::util::{bun_hash, join, parse_iso, stamp_of};

/// a file and its stamp
pub type Stamped = (String, String);

pub struct Export {
    /// the directory's name, a date
    pub name: String,
    pub conversations: Option<Stamped>,
    pub memories: Vec<Stamped>,
}

/// the exports, oldest first
pub type Look = Vec<Export>;

fn names(dir: &str) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    out.sort();
    out
}

pub fn look(web_dirs: &[String]) -> Look {
    let stamped = |path: String| stamp_of(&path).map(|s| (path, s));
    let dirs = web_dirs.iter().flat_map(|d| names(d).into_iter().map(move |n| (join(d, &n), n)));
    dirs.filter(|(dir, _)| std::fs::metadata(dir).is_ok_and(|m| m.is_dir()))
        .map(|(dir, name)| {
            let memory = join(&dir, "memories");
            let memories = names(&memory).into_iter().filter(|n| n.ends_with(".json")).filter_map(|n| stamped(join(&memory, &n))).collect();
            Export { name, conversations: stamped(join(&dir, "conversations.json")), memories }
        })
        .collect()
}

pub fn key(path: &str) -> String {
    format!("web_file:{path}")
}

pub fn pending(o: &Opts, now: &Now, meta: &Metas) -> bool {
    now.web.iter().any(|e| {
        e.conversations.iter().any(|(p, s)| meta.get(&key(p)) != Some(s))
            || o.web_memory && e.memories.iter().any(|(p, s)| meta.get(&super::memory::web_key(p)) != Some(s))
    })
}

pub fn sync(w: &mut Writer, now: &Now, meta: &mut Metas) -> Res<usize> {
    let mut sessions = 0;
    for (path, stamp) in now.web.iter().filter_map(|e| e.conversations.as_ref()) {
        if meta.get(&key(path)) == Some(stamp) {
            continue;
        }
        meta.set(w.db, &key(path), stamp)?;
        let Ok(raw) = std::fs::read(path) else { continue };
        for c in js::parse(&raw).into_iter().flat_map(Raw::items) {
            sessions += usize::from(conversation(w, c)?);
        }
    }
    Ok(sessions)
}

fn ms(iso: Option<Raw>, fallback: f64) -> f64 {
    iso.and_then(Raw::str).and_then(|s| parse_iso(&s)).unwrap_or(fallback)
}

fn text(v: Option<Raw>) -> Option<String> {
    v.and_then(Raw::str).filter(|s| !s.is_empty()).map(|s| s.into_owned())
}

fn conversation(w: &mut Writer, c: Raw) -> Res<bool> {
    let [uuid, name, summary, created, updated, messages] = c.fields(["uuid", "name", "summary", "created_at", "updated_at", "chat_messages"]);
    let Some(id) = uuid.and_then(Raw::str) else { return Ok(false) };
    let created = ms(created, 0.0);
    let updated = ms(updated, created);
    let mut s =
        w.session(Meta { id: &id, source: "web", ts: created, updated_ts: updated, title: text(name), directory: "claude.ai".into(), agent: None, parent: None })?;
    let seen = |w: &Writer, s: &Session, msg: &str| -> Res<bool> {
        Ok(s.waiting(msg) || w.db.prepare_cached("SELECT 1 FROM turns WHERE session_id = ? AND msg_id = ? LIMIT 1")?.exists([&*id, msg])?)
    };
    let mut messages: Vec<(f64, Raw)> = messages.into_iter().flat_map(Raw::items).map(|m| (ms(m.get("created_at"), 0.0), m)).collect();
    messages.sort_by(|a, b| a.0.total_cmp(&b.0));
    // older exports have tool_use and tool_result without ids: the call gets one, results are paired in order
    let mut unpaired: Vec<(String, String)> = Vec::new();
    for (_, m) in messages {
        let [uuid, at, content, sender, plain, attachments, files] = m.fields(["uuid", "created_at", "content", "sender", "text", "attachments", "files"]);
        let Some(msg) = uuid.and_then(Raw::str) else { continue };
        if seen(w, &s, &msg)? {
            continue;
        }
        let blocks = content.into_iter().flat_map(Raw::items);
        let turn = |role, kind, content| Turn { pos: 0, msg_id: msg.to_string(), ts: ms(at, created), role, kind, tool: None, call_id: None, content, model: None };
        if sender.and_then(Raw::str).as_deref() == Some("human") {
            let content = human(blocks.collect(), plain, attachments, files);
            if !blank(&content) {
                s.add(turn("user", "text", content));
            }
            continue;
        }
        for (i, b) in blocks.enumerate() {
            let [kind, text, thinking, name, call, input, use_id, output, is_error] =
                b.fields(["type", "text", "thinking", "name", "id", "input", "tool_use_id", "content", "is_error"]);
            let name = name.and_then(Raw::str).map(|s| s.into_owned());
            match kind.and_then(Raw::str).as_deref() {
                Some("text") => s.extend(visible(text).map(|t| turn("assistant", "text", t))),
                Some("thinking") => s.extend(visible(thinking).map(|t| turn("assistant", "reasoning", t))),
                Some("tool_use") => {
                    let name = name.unwrap_or_else(|| "tool".into());
                    let call = self::text(call).unwrap_or_else(|| {
                        let call = format!("{msg}:{i}");
                        unpaired.push((call.clone(), name.clone()));
                        call
                    });
                    s.add(Turn { call_id: Some(call), ..turn("assistant", "tool", format!("[{name}] {}", json(input))) }.of(name));
                }
                Some("tool_result") => {
                    let out = result_text(output, is_error);
                    let call = self::text(use_id).or_else(|| {
                        let i = unpaired.iter().position(|(_, n)| Some(n) == name.as_ref())?;
                        Some(unpaired.remove(i).0)
                    });
                    let merged = match &call {
                        Some(c) => s.merge_output(w, c, &out)?,
                        None => false,
                    };
                    if !merged {
                        s.add(Turn { call_id: call, tool: name, ..turn("tool", "tool", format!("[result]\n{out}")) });
                    }
                }
                // injected_prompt_block (date notes), token_budget: not conversation
                _ => {}
            }
        }
    }
    // claude.ai's own summary as one more turn; when a later export has another one, that is appended too
    if let Some(summary) = visible(summary) {
        let msg_id = format!("summary:{}", bun_hash(summary.as_bytes()));
        if !seen(w, &s, &msg_id)? {
            s.add(Turn { pos: 0, msg_id, ts: updated, role: "system", kind: "summary", tool: None, call_id: None, content: summary, model: None });
        }
    }
    s.save(w)
}

fn human(blocks: Vec<Raw>, plain: Option<Raw>, attachments: Option<Raw>, files: Option<Raw>) -> String {
    let kinds: Vec<_> = blocks.iter().map(|b| b.text("type").unwrap_or_default()).collect();
    let texts: Vec<_> = blocks.iter().zip(&kinds).filter(|(_, k)| *k == "text").map(|(b, _)| b.text("text").unwrap_or_default()).collect();
    let mut parts: Vec<String> = Vec::new();
    parts.extend(Some(texts.join("\n")).filter(|t| !t.is_empty()).or_else(|| text(plain)));
    parts.extend(kinds.iter().filter(|k| *k == "image" || *k == "document").map(|k| format!("[{k}]")));
    for a in attachments.into_iter().flat_map(Raw::items) {
        let [name, content] = a.fields(["file_name", "extracted_content"]);
        let content = content.and_then(Raw::str).map_or_else(String::new, |c| format!("\n{c}"));
        parts.push(format!("[attached: {}]{content}", name.and_then(Raw::str).unwrap_or("file".into())));
    }
    let files: Vec<String> = files.into_iter().flat_map(Raw::items).filter_map(|f| text(f.get("file_name"))).collect();
    if !files.is_empty() {
        parts.push(format!("[files: {}]", files.join(", ")));
    }
    parts.join("\n")
}
