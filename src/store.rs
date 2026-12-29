//! index.sqlite: the searchable copy of every source log, in the schema (v5) of the TypeScript version, which
//! may have the same file open at the same time. It outlives the logs: Claude Code deletes old transcripts,
//! the index keeps them. So this never drops or rebuilds anything it did not create.

use crate::js;
use crate::util::fmt_date;
use rusqlite::types::{Assign, ToSql};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::collections::HashMap;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub const SCHEMA_VERSION: i64 = 5;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS watermarks (session_id TEXT PRIMARY KEY, msg_seq INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS file_watermarks (session_id TEXT PRIMARY KEY, path TEXT NOT NULL, offset INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS history_sessions (session_id TEXT PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS sessions (
  session_id TEXT PRIMARY KEY, source TEXT NOT NULL, session_index INTEGER NOT NULL, date TEXT NOT NULL, ts INTEGER NOT NULL,
  updated_ts INTEGER NOT NULL, title TEXT, directory TEXT NOT NULL, agent TEXT, parent_id TEXT, turn_count INTEGER NOT NULL, preview TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS turns (
  id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, source TEXT NOT NULL, session_index INTEGER NOT NULL, seq INTEGER NOT NULL,
  msg_seq INTEGER NOT NULL, msg_id TEXT NOT NULL, ts INTEGER NOT NULL, date TEXT NOT NULL, role TEXT NOT NULL, kind TEXT NOT NULL, tool TEXT,
  call_id TEXT, content TEXT NOT NULL, model TEXT, UNIQUE(session_id, seq)
);
CREATE INDEX IF NOT EXISTS turns_ts_idx ON turns(ts);
CREATE INDEX IF NOT EXISTS turns_call_idx ON turns(session_id, call_id) WHERE call_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS turns_model_idx ON turns(model) WHERE model IS NOT NULL;
CREATE INDEX IF NOT EXISTS sessions_ts_idx ON sessions(ts);
CREATE TABLE IF NOT EXISTS flagged (session_id TEXT NOT NULL, from_seq INTEGER NOT NULL, to_seq INTEGER, PRIMARY KEY (session_id, from_seq)) WITHOUT ROWID;
CREATE VIRTUAL TABLE IF NOT EXISTS turns_fts USING fts5(content, content='turns', content_rowid='id', tokenize='porter unicode61');
";

/// open for writing, creating what is missing
pub fn open_index(path: &str) -> Res<Connection> {
    if let Some(dir) = Path::new(path).parent() {
        // transcripts carry whatever was pasted into a session: the copy stays as private as the originals
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    // SQLite's own handler sleeps longer and longer (up to 100 ms) while the lock is held for a few
    db.busy_handler(Some(|tries| {
        std::thread::sleep(std::time::Duration::from_millis(1));
        tries < 10_000
    }))?;
    db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY; PRAGMA foreign_keys = OFF;")?;
    tune(&db, 32)?;
    let has = |name: &str| db.query_row("SELECT 1 FROM sqlite_master WHERE name = ?", [name], |_| Ok(())).optional().map(|r| r.is_some());
    if has("turns")? {
        let version: Option<String> = db.query_row("SELECT value FROM meta WHERE key = 'schema_version'", [], |r| r.get(0)).optional()?;
        let model: bool = db.query_row("SELECT COUNT(*) FROM pragma_table_info('turns') WHERE name = 'model'", [], |r| r.get(0))?;
        let version = version.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        if version > SCHEMA_VERSION || !model {
            return Err(format!("{path} has schema v{version}, this version reads v{SCHEMA_VERSION}: open it once with the TypeScript version").into());
        }
        if !has("flagged")? {
            db.execute_batch(SCHEMA)?;
        }
    } else {
        db.execute_batch(&format!("BEGIN IMMEDIATE; {SCHEMA} INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '{SCHEMA_VERSION}'); COMMIT;"))?;
    }
    db.set_prepared_statement_cache_capacity(64);
    Ok(db)
}

/// reads go through the page cache of the kernel instead of being copied page by page
pub fn tune(db: &Connection, cache_mb: i64) -> rusqlite::Result<()> {
    db.pragma_update(None, "mmap_size", 0x7fff_0000_i64)?;
    db.pragma_update(None, "cache_size", -1024 * cache_mb)
}

/// milliseconds: whole numbers go in as INTEGER, file times keep their fraction as REAL, as in the TypeScript version
#[derive(Clone, Copy, PartialEq, PartialOrd, Debug)]
pub struct Ms(pub f64);

impl ToSql for Ms {
    fn to_sql(&self, a: Assign) -> rusqlite::Result<()> {
        if self.0.fract() == 0.0 { (self.0 as i64).to_sql(a) } else { self.0.to_sql(a) }
    }
}

pub fn get_ms(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Ms> {
    Ok(Ms(match r.get_ref(i)? {
        rusqlite::types::ValueRef::Integer(n) => n as f64,
        rusqlite::types::ValueRef::Real(n) => n,
        _ => 0.0,
    }))
}

pub struct Turn {
    /// position in the source: opencode message seq, or byte offset of the transcript line
    pub pos: i64,
    pub msg_id: String,
    pub ts: f64,
    pub role: &'static str,
    pub kind: &'static str,
    pub tool: Option<String>,
    pub call_id: Option<String>,
    pub content: String,
    /// exact on assistant turns, inferred from neighbor replies on user/system turns, None when unknown
    pub model: Option<String>,
}

impl Turn {
    /// a call of this tool
    pub fn of(self, tool: String) -> Turn {
        Turn { tool: Some(tool), ..self }
    }
}

pub struct Meta<'a> {
    pub id: &'a str,
    pub source: &'static str,
    pub ts: f64,
    pub updated_ts: f64,
    pub title: Option<String>,
    pub directory: String,
    pub agent: Option<String>,
    pub parent: Option<String>,
}

/// all index writes, shared by the sources; used inside one transaction
pub struct Writer<'a> {
    pub db: &'a Connection,
    pub turns: usize,
    max_index: Option<i64>,
}

/// a session open for appending. New turns wait in memory until `save`, so a tool result that arrives in the
/// same batch joins its call before the text is tokenized, not after
pub struct Session {
    id: String,
    source: &'static str,
    index: i64,
    existed: bool,
    ts: f64,
    updated_ts: f64,
    title: Option<String>,
    directory: String,
    agent: Option<String>,
    parent: Option<String>,
    preview: String,
    turn_count: i64,
    /// seq of the first turn in `new`
    first: i64,
    new: Vec<Turn>,
    calls: HashMap<String, usize>,
}

impl Extend<Turn> for Session {
    fn extend<I: IntoIterator<Item = Turn>>(&mut self, turns: I) {
        turns.into_iter().for_each(|t| self.add(t));
    }
}

const INSERT_TURN: &str = "INSERT OR IGNORE INTO turns (session_id, source, session_index, seq, msg_seq, msg_id, ts, date, role, kind, tool, call_id, content, model)
  VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
const INSERT_FTS: &str = "INSERT INTO turns_fts (rowid, content) VALUES (?, ?)";
const DELETE_FTS: &str = "INSERT INTO turns_fts (turns_fts, rowid, content) VALUES ('delete', ?, ?)";

impl<'a> Writer<'a> {
    pub fn new(db: &'a Connection) -> Self {
        Writer { db, turns: 0, max_index: None }
    }

    pub fn session(&mut self, m: Meta) -> Res<Session> {
        let old = self
            .db
            .prepare_cached("SELECT session_index, turn_count, preview, title, directory, ts FROM sessions WHERE session_id = ?")?
            .query_row([m.id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, String>(4)?, get_ms(r, 5)?))
            })
            .optional()?;
        let mut s = Session {
            id: m.id.to_owned(),
            source: m.source,
            index: 0,
            existed: old.is_some(),
            ts: m.ts,
            updated_ts: m.updated_ts,
            title: m.title,
            directory: m.directory,
            agent: m.agent,
            parent: m.parent,
            preview: String::new(),
            turn_count: 0,
            first: 0,
            new: Vec::new(),
            calls: HashMap::new(),
        };
        match old {
            Some((index, count, preview, title, directory, ts)) => {
                s.index = index;
                s.turn_count = count;
                s.first = count;
                s.preview = preview;
                s.title = s.title.or(title);
                if !directory.is_empty() {
                    s.directory = directory;
                }
                s.ts = ts.0;
            }
            None => {
                let max = match self.max_index {
                    Some(m) => m,
                    None => self.db.query_row("SELECT COALESCE(MAX(session_index), 0) FROM sessions", [], |r| r.get(0))?,
                };
                self.max_index = Some(max);
                s.index = max + 1;
            }
        }
        Ok(s)
    }

    /// forget a session entirely (its source file was rewritten)
    pub fn drop_session(&mut self, id: &str) -> Res<()> {
        let mut turns = self.db.prepare_cached("SELECT id, content FROM turns WHERE session_id = ?")?;
        let mut del = self.db.prepare_cached(DELETE_FTS)?;
        let mut rows = turns.query([id])?;
        while let Some(r) = rows.next()? {
            del.execute(params![r.get::<_, i64>(0)?, r.get_ref(1)?])?;
        }
        for sql in ["DELETE FROM turns WHERE session_id = ?", "DELETE FROM sessions WHERE session_id = ?", "DELETE FROM flagged WHERE session_id = ?"] {
            self.db.prepare_cached(sql)?.execute([id])?;
        }
        // it may have held the highest index
        self.max_index = None;
        Ok(())
    }
}

impl Session {
    pub fn set_title(&mut self, t: Option<String>) {
        if t.as_ref().is_some_and(|t| !t.is_empty()) {
            self.title = t;
        }
    }

    pub fn set_preview(&mut self, p: &str) {
        self.preview = js::preview(p);
    }

    pub fn add(&mut self, t: Turn) {
        if t.ts > self.updated_ts {
            self.updated_ts = t.ts;
        }
        if self.preview.is_empty() && t.role == "user" && t.kind == "text" {
            self.preview = js::preview(&t.content);
        }
        if let Some(c) = &t.call_id {
            self.calls.insert(c.clone(), self.new.len());
        }
        self.turn_count += 1;
        self.new.push(t);
    }

    /// a turn of this message is waiting to be written
    pub fn waiting(&self, msg_id: &str) -> bool {
        self.new.iter().any(|t| t.msg_id == msg_id)
    }

    /// append a tool result to its call's turn; false when the call is not indexed
    pub fn merge_output(&mut self, w: &Writer, call_id: &str, output: &str) -> Res<bool> {
        const SEP: &str = "\n--- output ---\n";
        if let Some(&i) = self.calls.get(call_id) {
            let c = &mut self.new[i].content;
            c.reserve(SEP.len() + output.len());
            c.push_str(SEP);
            c.push_str(output);
            return Ok(true);
        }
        if !self.existed {
            return Ok(false);
        }
        let row =
            w.db.prepare_cached("SELECT id, content FROM turns WHERE session_id = ? AND call_id = ? ORDER BY id DESC LIMIT 1")?
                .query_row([&self.id, call_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                .optional()?;
        let Some((id, old)) = row else { return Ok(false) };
        let content = format!("{old}{SEP}{output}");
        w.db.prepare_cached(DELETE_FTS)?.execute(params![id, old])?;
        w.db.prepare_cached("UPDATE turns SET content = ? WHERE id = ?")?.execute(params![content, id])?;
        w.db.prepare_cached(INSERT_FTS)?.execute(params![id, content])?;
        Ok(true)
    }

    /// Give turns without a model that of their neighbors: the reply that answered the prompt, else the one
    /// before it. The turns already in the index either all have one or none does (this ran on them too), so
    /// the last of them says what the rest looks like.
    pub fn fill_models(&mut self, w: &Writer) -> Res<()> {
        let mut before: Option<String> = None;
        if self.first > 0 {
            before =
                w.db.prepare_cached("SELECT model FROM turns WHERE session_id = ? AND seq = ?")?
                    .query_row(params![self.id, self.first - 1], |r| r.get(0))
                    .optional()?
                    .flatten();
            if before.is_none()
                && let Some(m) = self.new.iter().find_map(|t| t.model.as_ref())
            {
                w.db.prepare_cached("UPDATE turns SET model = ? WHERE session_id = ? AND model IS NULL")?.execute(params![m, self.id])?;
            }
        }
        let mut next: Option<String> = None;
        let mut after: Vec<Option<String>> = vec![None; self.new.len()];
        for (i, t) in self.new.iter().enumerate().rev() {
            if t.model.is_some() {
                next = t.model.clone();
            } else {
                after[i] = next.clone();
            }
        }
        for (t, after) in self.new.iter_mut().zip(after) {
            if t.model.is_none() {
                t.model = after.or_else(|| before.clone());
            }
            before = t.model.clone();
        }
        Ok(())
    }

    /// write the waiting turns
    pub fn flush(&mut self, w: &mut Writer) -> Res<()> {
        let mut turn = w.db.prepare_cached(INSERT_TURN)?;
        let mut fts = w.db.prepare_cached(INSERT_FTS)?;
        for t in self.new.drain(..) {
            let n = turn.execute(params![
                self.id,
                self.source,
                self.index,
                self.first,
                t.pos,
                t.msg_id,
                Ms(t.ts),
                fmt_date(t.ts),
                t.role,
                t.kind,
                t.tool,
                t.call_id,
                t.content,
                t.model
            ])?;
            if n > 0 {
                fts.execute(params![w.db.last_insert_rowid(), t.content])?;
                w.turns += 1;
            }
            self.first += 1;
        }
        self.calls.clear();
        self.existed |= self.first > 0;
        Ok(())
    }

    /// write the waiting turns and the session row; skipped while it has no turns
    pub fn save(&mut self, w: &mut Writer) -> Res<bool> {
        if self.turn_count == 0 && !self.existed {
            return Ok(false);
        }
        self.flush(w)?;
        w.db.prepare_cached(
            "INSERT INTO sessions (session_id, source, session_index, date, ts, updated_ts, title, directory, agent, parent_id, turn_count, preview)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(session_id) DO UPDATE SET updated_ts = excluded.updated_ts, title = excluded.title, agent = excluded.agent,
               turn_count = excluded.turn_count, preview = excluded.preview",
        )?
        .execute(params![
            self.id,
            self.source,
            self.index,
            fmt_date(self.ts),
            Ms(self.ts),
            Ms(self.updated_ts),
            self.title,
            self.directory,
            self.agent,
            self.parent,
            self.turn_count,
            self.preview
        ])?;
        w.max_index = w.max_index.map(|m| m.max(self.index));
        Ok(true)
    }
}
