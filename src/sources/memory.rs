//! The curated memory stores, as two sources. They are files that change, so the index keeps them like a log: one
//! session per memory, one turn per distinct version of its text, and a "[deleted]" turn when a live file is gone.
//!
//!   claude-memory  Claude Code auto memory, <projects>/<project>/memory/*.md. Session `claude-memory:<project>/<file>`,
//!                  title = frontmatter name, agent = memory type, directory = the project's cwd
//!   web-memory     claude.ai memory from the data exports, <web dir>/<export date>/memories/*.json.
//!                  Session `claude.ai-memory/<key>`

use super::web::Export;
use crate::indexer::{Look, Metas};
use crate::js::{self, Raw, blank, is_space};
use crate::opts::Opts;
use crate::scan::MemoryFile;
use crate::store::{Meta, Res, Turn, Writer};
use crate::util::{bun_hash, join, now_ms, parse_iso, stamp, time_ms};
use memchr::memmem;
use rusqlite::OptionalExtension;
use std::collections::{HashMap, HashSet};
use std::io::Read;

const FILE: &str = "cmem_file:";

pub fn web_key(path: &str) -> String {
    format!("webmem_file:{path}")
}

fn changed(f: &MemoryFile, meta: &Metas) -> Option<(String, String)> {
    let (key, stamp) = (format!("{FILE}{}", f.path), stamp(f.size, f.mtime));
    (meta.get(&key) != Some(&stamp)).then_some((key, stamp))
}

/// indexed files of the live tree that are not there any more, as (project, file name)
fn gone<'a>(o: &Opts, now: &Look, meta: &'a Metas) -> Vec<(&'a str, &'a str)> {
    if !now.live.readable {
        return Vec::new();
    }
    let present: HashSet<(&str, &str)> = now.live.memory.iter().map(|f| (f.project.as_str(), f.name.as_str())).collect();
    let root = format!("{FILE}{}/", o.claude_dir);
    meta.0
        .range(root.clone()..)
        .map_while(|(k, v)| Some((k.strip_prefix(&root)?, v)))
        .filter(|(_, v)| *v != "deleted")
        .filter_map(|(rel, _)| rel.split_once("/memory/"))
        .filter(|at| !at.0.contains('/') && !at.1.contains('/') && !present.contains(at))
        .collect()
}

pub fn pending(o: &Opts, now: &Look, meta: &Metas) -> bool {
    now.archive.memory.iter().chain(&now.live.memory).any(|f| changed(f, meta).is_some()) || !gone(o, now, meta).is_empty()
}

fn version_id(text: &str) -> String {
    format!("v:{}", bun_hash(text.as_bytes()))
}

fn last_version(w: &Writer, session: &str) -> Res<Option<String>> {
    Ok(w.db.prepare_cached("SELECT msg_id FROM turns WHERE session_id = ? ORDER BY seq DESC LIMIT 1")?.query_row([session], |r| r.get(0)).optional()?)
}

fn turn(msg_id: String, ts: f64, content: String) -> Turn {
    Turn { pos: 0, msg_id, ts, role: "system", kind: "memory", tool: None, call_id: None, content, model: None }
}

/// archives first (older copies), then the live files, so that versions land in order of time
pub fn sync(w: &mut Writer, o: &Opts, now: &Look, meta: &mut Metas) -> Res<usize> {
    let mut sessions = 0;
    let mut cwds = Cwds { roots: std::iter::once(&o.claude_dir).chain(&o.archive_dirs).map(String::as_str).collect(), encoded: None, known: HashMap::new() };
    for f in now.archive.memory.iter().chain(&now.live.memory) {
        let Some((key, stamp)) = changed(f, meta) else { continue };
        meta.set(w.db, &key, &stamp)?;
        let (Ok(text), Ok(st)) = (std::fs::read(&f.path), std::fs::metadata(&f.path)) else { continue };
        let text = js::into_string(text);
        let (id, version) = (format!("claude-memory:{}/{}", f.project, f.name), version_id(&text));
        if last_version(w, &id)?.as_ref() == Some(&version) {
            continue;
        }
        let (mtime, birth) = (time_ms(st.modified()), time_ms(st.created()));
        let [name, description, kind] = frontmatter(&text);
        let index = f.name == "MEMORY.md";
        let mut s = w.session(Meta {
            id: &id,
            source: "claude-memory",
            ts: if birth == 0.0 { mtime } else { birth },
            updated_ts: mtime,
            title: Some(if index {
                "MEMORY.md (memory index)".into()
            } else {
                name.filter(|n| !n.is_empty()).unwrap_or_else(|| f.name.strip_suffix(".md").unwrap_or(&f.name).into())
            }),
            directory: cwds.of(w, f)?,
            agent: if index { Some("index".into()) } else { kind },
            parent: None,
        })?;
        if let Some(d) = description.filter(|d| !d.is_empty()) {
            s.set_preview(&d);
        }
        s.add(turn(version, mtime, text));
        sessions += usize::from(s.save(w)?);
    }
    let gone: Vec<(String, String)> = gone(o, now, meta).into_iter().map(|(p, n)| (p.into(), n.into())).collect();
    for (project, name) in gone {
        let (id, ts) = (format!("claude-memory:{project}/{name}"), now_ms());
        let agent = w.db.prepare_cached("SELECT agent FROM sessions WHERE session_id = ?")?.query_row([&id], |r| r.get(0)).optional()?.flatten();
        let mut s = w.session(Meta { id: &id, source: "claude-memory", ts, updated_ts: ts, title: None, directory: String::new(), agent, parent: None })?;
        s.add(turn("deleted".into(), ts, format!("[deleted] {name} was removed from {project}/memory")));
        sessions += usize::from(s.save(w)?);
        meta.set(w.db, &format!("{FILE}{}/{project}/memory/{name}", o.claude_dir), "deleted")?;
    }
    Ok(sessions)
}

/// where a project's sessions ran. Its directory name can't be decoded ('-' is both '/' and '-'), so: the directory
/// of an indexed session that encodes to it, else the cwd in a transcript, else the memory directory itself
struct Cwds<'a> {
    roots: Vec<&'a str>,
    encoded: Option<HashMap<String, String>>,
    known: HashMap<String, String>,
}

impl Cwds<'_> {
    fn of(&mut self, w: &Writer, f: &MemoryFile) -> Res<String> {
        if let Some(d) = self.known.get(&f.project) {
            return Ok(d.clone());
        }
        if self.encoded.is_none() {
            let mut q = w.db.prepare("SELECT DISTINCT directory FROM sessions WHERE directory != '' AND source IN ('claude', 'archive', 'opencode')")?;
            let dirs = q.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            self.encoded = Some(dirs.into_iter().map(|d| (encode(&d), d)).collect());
        }
        let cwd = match self.encoded.as_ref().and_then(|e| e.get(&f.project)) {
            Some(d) => Some(d.clone()),
            None => self.roots.iter().find_map(|r| project_cwd(&join(r, &f.project))),
        };
        let cwd = cwd.filter(|c| !c.is_empty()).unwrap_or_else(|| f.path[..f.path.len() - f.name.len() - 1].to_owned());
        self.known.insert(f.project.clone(), cwd.clone());
        Ok(cwd)
    }
}

/// Claude Code turns everything but letters and digits into '-'
fn encode(dir: &str) -> String {
    let mut out = String::with_capacity(dir.len());
    for c in dir.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else {
            out.extend(std::iter::repeat_n('-', c.len_utf16()));
        }
    }
    out
}

/// the cwd in the newest transcripts of a project directory
fn project_cwd(dir: &str) -> Option<String> {
    let mut files: Vec<(f64, std::path::PathBuf)> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_name().as_encoded_bytes().ends_with(b".jsonl"))
        .map(|e| (time_ms(std::fs::metadata(e.path()).and_then(|m| m.modified())), e.path()))
        .collect();
    files.sort_by(|a, b| b.0.total_cmp(&a.0));
    files.iter().take(3).find_map(|(_, path)| {
        let mut head = Vec::new();
        std::fs::File::open(path).ok()?.take(256 * 1024).read_to_end(&mut head).ok()?;
        const KEY: &[u8] = b"\"cwd\":";
        memmem::find_iter(&head, KEY).find_map(|i| {
            let value = &head[i + KEY.len()..];
            let end = (1..value.len()).scan(false, |escaped, j| {
                let quote = value[j] == b'"' && !*escaped;
                *escaped = value[j] == b'\\' && !*escaped;
                Some((j, quote))
            });
            let end = end.take_while(|_| value[0] == b'"').find(|(_, quote)| *quote)?.0;
            js::parse(&value[..=end])?.str().map(|s| s.into_owned())
        })
    })
}

/// name, description and type from the head of a memory file
fn frontmatter(text: &str) -> [Option<String>; 3] {
    let mut out = [None, None, None];
    let Some(head) = text.strip_prefix("---\n").and_then(|t| t.find("\n---").map(|end| &t[..end])) else { return out };
    for line in head.split('\n') {
        let line = line.trim_start_matches(is_space);
        for (i, key) in ["name:", "description:", "type:"].iter().enumerate() {
            if let Some(v) = line.strip_prefix(key)
                && out[i].is_none()
            {
                out[i] = value(v);
            }
        }
    }
    out
}

fn value(v: &str) -> Option<String> {
    let ends_line = |c: char| matches!(c, '\r' | '\u{2028}' | '\u{2029}');
    let v = match js::trim(v) {
        "" => &v[v.char_indices().rev().find(|(_, c)| !ends_line(*c)).map(|(i, _)| i)?..],
        t if t.contains(ends_line) => return None,
        t => t,
    };
    let v = v.strip_prefix(['"', '\'']).unwrap_or(v);
    Some(v.strip_suffix(['"', '\'']).unwrap_or(v).to_owned())
}

pub fn sync_web(w: &mut Writer, now: &Look, meta: &mut Metas) -> Res<usize> {
    let mut sessions = 0;
    for Export { name, memories, .. } in &now.web {
        for (path, stamp) in memories {
            if meta.get(&web_key(path)) == Some(stamp) {
                continue;
            }
            meta.set(w.db, &web_key(path), stamp)?;
            let Ok(raw) = std::fs::read(path) else { continue };
            // unzip keeps the 1980 times of the archive: the date is the export directory's name
            let ts = parse_iso(name).unwrap_or_else(|| time_ms(std::fs::metadata(path).and_then(|m| m.modified())));
            // conversations_memory: string; anything else with "memory" in its name may be {id: text}
            let mut entries: Vec<(String, String)> = Vec::new();
            for (k, v) in js::parse(&raw).map(Raw::entries).unwrap_or_default() {
                if !k.contains("memory") {
                    continue; // account_uuid
                }
                match v.str() {
                    Some(text) => entries.push((k.into_owned(), text.into_owned())),
                    None => entries.extend(v.entries().into_iter().filter_map(|(k2, v2)| Some((format!("{k}/{k2}"), v2.str()?.into_owned())))),
                }
            }
            for (k, text) in entries {
                let (id, version) = (format!("claude.ai-memory/{k}"), version_id(&text));
                if blank(&text) || last_version(w, &id)?.as_ref() == Some(&version) {
                    continue;
                }
                let title = if k == "conversations_memory" { "claude.ai memory".into() } else { format!("claude.ai memory: {k}") };
                let mut s =
                    w.session(Meta { id: &id, source: "web-memory", ts, updated_ts: ts, title: Some(title), directory: "claude.ai".into(), agent: None, parent: None })?;
                s.set_preview(&text);
                s.add(turn(version, ts, text));
                sessions += usize::from(s.save(w)?);
            }
        }
    }
    Ok(sessions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_reads_like_the_typescript_one() {
        let [name, description, kind] = frontmatter("---\nname: \"a b\"\ndescription:  x: y \r\nmetadata:\n  type: feedback\nname: second\n---\nbody");
        assert_eq!((name.as_deref(), description.as_deref(), kind.as_deref()), (Some("a b"), Some("x: y"), Some("feedback")));
        assert_eq!(frontmatter("name: x"), [None, None, None]);
        assert_eq!(encode("/home/é/a_b"), "-home---a-b");
    }
}
