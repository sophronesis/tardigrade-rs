//! One look at the transcript trees: every transcript and memory file with size and time. This is what a
//! sync with nothing to do costs, so directories are read once and files statted relative to them.

use crate::util::{join, par_map, time_ms};
use std::collections::HashMap;
use std::fs::{self, DirEntry};

pub struct Transcript {
    pub path: String,
    pub session: String,
    /// the session a subagent belongs to
    pub parent: Option<String>,
    pub size: u64,
    pub mtime: f64,
}

pub struct MemoryFile {
    pub path: String,
    pub project: String,
    pub name: String,
    pub size: u64,
    pub mtime: f64,
}

#[derive(Default)]
pub struct Tree {
    pub transcripts: Vec<Transcript>,
    /// <project>/memory/*.md, sorted
    pub memory: Vec<MemoryFile>,
    /// false: the root could not be read, which must not look like everything in it was deleted
    pub readable: bool,
}

const THREADS: usize = 4;

/// size and mtime, following a symlink
fn stat(e: &DirEntry) -> Option<(u64, f64)> {
    let link = e.file_type().is_ok_and(|t| t.is_symlink());
    let m = if link { fs::metadata(e.path()) } else { e.metadata() }.ok()?;
    Some((m.len(), time_ms(m.modified())))
}

fn may_be_dir(e: &DirEntry) -> bool {
    e.file_type().is_ok_and(|t| t.is_dir() || t.is_symlink())
}

pub fn tree(root: &str) -> Tree {
    let Ok(dir) = fs::read_dir(root) else { return Tree::default() };
    let projects: Vec<String> = dir.flatten().filter(may_be_dir).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let parts = par_map(THREADS, &projects, |p| project(root, p));
    let mut out = Tree { readable: true, ..Tree::default() };
    for (t, m) in parts {
        out.transcripts.extend(t);
        out.memory.extend(m);
    }
    out.memory.sort_by(|a, b| (&a.project, &a.name).cmp(&(&b.project, &b.name)));
    out
}

fn project(root: &str, project: &str) -> (Vec<Transcript>, Vec<MemoryFile>) {
    let (mut out, mut memory) = (Vec::new(), Vec::new());
    let dir = join(root, project);
    let Ok(entries) = fs::read_dir(&dir) else { return (out, memory) };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(id) = name.strip_suffix(".jsonl") {
            if let Some((size, mtime)) = stat(&e) {
                out.push(Transcript { path: join(&dir, &name), session: id.to_owned(), parent: None, size, mtime });
            }
        } else if may_be_dir(&e) {
            let sub = join(&dir, &name);
            if name == "memory" {
                memory_files(&sub, project, &mut memory);
            }
            agents(&join(&sub, "subagents"), &name, 0, &mut out);
        }
    }
    (out, memory)
}

fn memory_files(dir: &str, project: &str, out: &mut Vec<MemoryFile>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".md")
            && let Some((size, mtime)) = stat(&e)
        {
            out.push(MemoryFile { path: join(dir, &name), project: project.to_owned(), name, size, mtime });
        }
    }
}

/// agent-*.jsonl anywhere below subagents/ (Task agents directly, Workflow agents in workflows/wf_<id>/)
fn agents(dir: &str, parent: &str, depth: u32, out: &mut Vec<Transcript>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with("agent-") && name.ends_with(".jsonl") {
            if let Some((size, mtime)) = stat(&e) {
                out.push(Transcript { path: join(dir, &name), session: name[..name.len() - 6].to_owned(), parent: Some(parent.to_owned()), size, mtime });
            }
        } else if depth < 3 && !name.contains('.') && may_be_dir(&e) {
            agents(&join(dir, &name), parent, depth + 1, out);
        }
    }
}

/// every session's largest copy: the files are append-only, so the others are prefixes of it
pub fn largest(files: Vec<Transcript>) -> Vec<Transcript> {
    let mut at: HashMap<String, usize> = HashMap::with_capacity(files.len());
    let mut out: Vec<Transcript> = Vec::with_capacity(files.len());
    for f in files {
        match at.get(&f.session) {
            Some(&i) if f.size > out[i].size => out[i] = f,
            Some(_) => {}
            None => {
                at.insert(f.session.clone(), out.len());
                out.push(f);
            }
        }
    }
    out
}
