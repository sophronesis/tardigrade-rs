//! sync(): copy everything past the watermarks from the logs into the index. No LLM, no summaries.
//!
//! First a look at the file system without any lock; most calls end there, because nothing changed. Only when
//! something did, one transaction (BEGIN IMMEDIATE: other servers and the TypeScript version may share the index).

use crate::flagged;
use crate::opts::Opts;
use crate::scan::{self, Transcript, Tree};
use crate::sources::{claude, memory, opencode, shell, web};
use crate::store::{Res, Writer, open_index};
use crate::util::now_ms;
use rusqlite::{Connection, params};
use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

/// the meta table, kept in memory between syncs
#[derive(Default)]
pub struct Metas(pub BTreeMap<String, String>);

impl Metas {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    pub fn num(&self, key: &str) -> i64 {
        self.get(key).and_then(|v| v.parse().ok()).unwrap_or(0)
    }

    pub fn set(&mut self, db: &Connection, key: &str, value: &str) -> Res<()> {
        db.prepare_cached("INSERT INTO meta (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")?.execute([key, value])?;
        self.0.insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    pub fn remove(&mut self, db: &Connection, key: &str) -> Res<()> {
        db.prepare_cached("DELETE FROM meta WHERE key = ?")?.execute([key])?;
        self.0.remove(key);
        Ok(())
    }

    /// entries whose key starts with `prefix`, without it
    pub fn under<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
        self.0.range(prefix.to_owned()..).map_while(move |(k, v)| Some((k.strip_prefix(prefix)?, v.as_str())))
    }
}

/// what the logs look like right now
pub struct Look {
    pub live: Tree,
    pub archive: Tree,
    pub history: Option<u64>,
    pub opencode: opencode::Stamps,
    pub web: web::Look,
    pub shell: shell::Look,
}

pub struct Index {
    pub opts: Opts,
    db: Connection,
    /// PRAGMA data_version the fields below were read at; it moves when another connection writes
    version: i64,
    meta: Metas,
    /// bytes of each transcript that are indexed
    offsets: HashMap<String, i64>,
    max_turn: i64,
    /// opencode.db as it was when everything in it had been copied
    opencode: Option<opencode::Stamps>,
    shell: shell::Cache,
    /// the last import was a big one, and left some 50 MB behind
    trim: bool,
}

pub struct Synced {
    pub sessions: usize,
    pub turns: usize,
    pub ms: u128,
    /// false when the slice was full before the index caught up
    pub done: bool,
}

/// what one source did
#[derive(Default)]
pub struct Step {
    pub sessions: usize,
    pub done: bool,
}

impl Index {
    pub fn open(opts: Opts) -> Res<Index> {
        let db = open_index(&opts.index_db)?;
        // the server checkpoints after it answered, not in front of the caller
        db.pragma_update(None, "wal_autocheckpoint", 0)?;
        Ok(Index { opts, db, version: -1, meta: Metas::default(), offsets: HashMap::new(), max_turn: 0, opencode: None, shell: shell::Cache::default(), trim: false })
    }

    /// read the bookkeeping again if anyone else wrote to the index
    fn refresh(&mut self) -> Res<()> {
        let version = self.db.prepare_cached("PRAGMA data_version")?.query_row([], |r| r.get(0))?;
        if version == self.version {
            return Ok(());
        }
        self.meta.0.clear();
        let mut q = self.db.prepare_cached("SELECT key, value FROM meta")?;
        for row in q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
            let (k, v) = row?;
            self.meta.0.insert(k, v);
        }
        self.offsets.clear();
        let mut q = self.db.prepare_cached("SELECT session_id, offset FROM file_watermarks")?;
        for row in q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
            let (k, v) = row?;
            self.offsets.insert(k, v);
        }
        self.max_turn = flagged::max_turn(&self.db)?;
        // the opencode watermarks may have moved, or a dropped session wants to come back: look again
        self.opencode = None;
        self.version = version;
        Ok(())
    }

    fn look(&self) -> Look {
        let o = &self.opts;
        let mut archive = Tree { readable: true, ..Tree::default() };
        let live = std::thread::scope(|s| {
            let live = s.spawn(|| scan::tree(&o.claude_dir));
            for dir in &o.archive_dirs {
                let t = scan::tree(dir);
                archive.transcripts.extend(t.transcripts);
                archive.memory.extend(t.memory);
            }
            live.join().unwrap()
        });
        Look {
            live: Tree { transcripts: scan::largest(live.transcripts), ..live },
            archive: Tree { transcripts: scan::largest(archive.transcripts), ..archive },
            history: std::fs::metadata(&o.claude_history).ok().map(|m| m.len()),
            opencode: opencode::stamps(&o.source_db),
            web: web::look(&o.web_dirs),
            shell: shell::look(o, &self.meta),
        }
    }

    fn dirty(&self, f: &Transcript) -> bool {
        f.size as i64 > self.offsets.get(&f.session).copied().unwrap_or(0)
    }

    fn work_to_do(&self, now: &Look) -> bool {
        let o = &self.opts;
        self.opencode.as_ref() != Some(&now.opencode)
            || now.live.transcripts.iter().chain(&now.archive.transcripts).any(|f| self.dirty(f))
            || claude::history_pending(o, now, &self.meta)
            || web::pending(o, now, &self.meta)
            || o.claude_memory && memory::pending(o, now, &self.meta)
            || shell::pending(now, &self.meta)
            || flagged::pending(&self.meta, self.max_turn)
    }

    /// copy what is new; at most one slice of transcripts per call (done = false: call again)
    pub fn sync(&mut self) -> Res<Synced> {
        let t0 = Instant::now();
        self.refresh()?;
        let now = self.look();
        let (mut sessions, mut turns, mut done) = (0, 0, true);
        if self.work_to_do(&now) {
            self.db.execute_batch("BEGIN IMMEDIATE")?;
            // whoever held the lock before may have copied some of it already
            match self.refresh().and_then(|()| self.copy(&now)).and_then(|r| Ok(self.db.execute_batch("COMMIT").map(|()| r)?)) {
                Ok(r) => (sessions, turns, done) = r,
                Err(e) => {
                    let _ = self.db.execute_batch("ROLLBACK");
                    self.version = -1;
                    return Err(e);
                }
            }
        }
        Ok(Synced { sessions, turns, ms: t0.elapsed().as_millis(), done })
    }

    fn copy(&mut self, now: &Look) -> Res<(usize, usize, bool)> {
        let Index { opts: o, db, meta, offsets, .. } = self;
        let changes = db.total_changes();
        let mut w = Writer::new(db);
        let mut seen = None;
        let mut step = Step { sessions: 0, done: true };
        if self.opencode.as_ref() != Some(&now.opencode) {
            let (s, settled) = opencode::sync(&mut w, o)?;
            step.sessions += s;
            if settled {
                seen = Some(now.opencode.clone());
            }
        } else {
            seen = self.opencode.take();
        }
        // live before archive: a session in both keeps source "claude", its archive copy is a shorter prefix and gets skipped
        for (files, source) in [(&now.live.transcripts, "claude"), (&now.archive.transcripts, "archive")] {
            if step.done {
                let s = claude::sync(&mut w, offsets, files, source)?;
                step = Step { sessions: step.sessions + s.sessions, done: s.done };
            }
        }
        if step.done {
            // only once every transcript is in: history fills the gaps transcripts leave
            step.sessions += claude::sync_history(&mut w, o, now, meta)?;
            step.sessions += web::sync(&mut w, now, meta)?;
            if o.claude_memory {
                step.sessions += memory::sync(&mut w, o, now, meta)?;
            }
            if o.web_memory {
                step.sessions += memory::sync_web(&mut w, now, meta)?;
            }
            let days = shell::sync(&mut w, o, now, meta, &mut self.shell)?;
            // the whole history is read again even if only today changed
            self.trim |= days > 0;
            step.sessions += days;
        }
        flagged::scan(db, meta)?;
        // without a change nothing is written, and the servers beside this one don't have to look again
        if db.total_changes() != changes {
            meta.set(db, "last_sync_ms", &now_ms().to_string())?;
        }
        if step.done && meta.get("model_backfill_v1").is_none() {
            // the TypeScript version fills in models of rows from before schema v5; there are none in an index made here
            let old: i64 = db.query_row("SELECT COUNT(*) FROM (SELECT 1 FROM turns WHERE model IS NOT NULL LIMIT 1)", [], |r| r.get(0))?;
            if old > 0 {
                meta.set(db, "model_backfill_v1", "done")?;
            }
        }
        let turns = w.turns;
        self.trim |= turns > 1_000;
        self.max_turn = flagged::max_turn(db)?;
        self.opencode = seen;
        Ok((step.sessions, turns, step.done))
    }

    /// for the time after an answer: move the write-ahead log into the database file once it is worth it (readers
    /// and writers go on meanwhile), and give back the memory an import took
    pub fn checkpoint(&mut self) -> Res<()> {
        if std::mem::take(&mut self.trim) {
            self.db.execute_batch("PRAGMA shrink_memory")?;
            #[cfg(target_env = "gnu")]
            unsafe {
                libc::malloc_trim(0)
            };
        }
        let wal = std::fs::metadata(format!("{}-wal", self.opts.index_db)).map_or(0, |m| m.len());
        if wal > 4 << 20 {
            self.db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))?;
        }
        Ok(())
    }

    pub fn set_offset(db: &Connection, offsets: &mut HashMap<String, i64>, f: &Transcript, end: i64) -> Res<()> {
        db.prepare_cached(
            "INSERT INTO file_watermarks (session_id, path, offset) VALUES (?, ?, ?)
             ON CONFLICT(session_id) DO UPDATE SET path = excluded.path, offset = excluded.offset",
        )?
        .execute(params![f.session, f.path, end])?;
        offsets.insert(f.session.clone(), end);
        Ok(())
    }
}
