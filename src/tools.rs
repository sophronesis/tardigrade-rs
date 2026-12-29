//! The four read-only `sessions_*` tools over index.sqlite, with the names, limits and output of the TypeScript
//! version (which got them from Tardigrade's multi-session log library).

use crate::flagged::{self, Window};
use crate::func::{self, Hidden};
use crate::js::{self, Clip, Obj, Raw, clip};
use crate::store::tune;
use rusqlite::fallible_iterator::FallibleIterator;
use rusqlite::types::{ToSql, Value, ValueRef};
use rusqlite::{Batch, Connection, OpenFlags, OptionalExtension, Row, params_from_iter};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock};

const MAX_LIST: i64 = 50;
const MAX_HITS: i64 = 25;
const MAX_TURNS: i64 = 60;
const MAX_ROWS: usize = 100;
const MAX_RECORD: usize = 32_768;
const MAX_QUERY: usize = 8_192;
const SNIPPET_TOKENS: u32 = 32;

const KINDS: [&str; 9] = ["text", "reasoning", "tool", "error", "synthetic", "compaction", "summary", "memory", "shell"];

/// what MCP clients are told about the tools, and how to use them
const SPECS: &str = include_str!("../assets/tools.json");
pub const INSTRUCTIONS: &str = include_str!("../assets/instructions.txt");

pub fn specs() -> &'static str {
    static COMPACT: LazyLock<String> = LazyLock::new(|| js::parse(SPECS.as_bytes()).map(Raw::to_json).unwrap_or_default());
    &COMPACT
}

pub struct Error(pub String);

impl From<String> for Error {
    fn from(s: String) -> Self {
        Error(s)
    }
}

impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Error(s.to_owned())
    }
}

impl From<Box<dyn std::error::Error + Send + Sync>> for Error {
    fn from(e: Box<dyn std::error::Error + Send + Sync>) -> Self {
        Error(e.to_string())
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        // SQLite's own words, without the statement around them
        Error(match e {
            rusqlite::Error::SqliteFailure(_, Some(msg)) | rusqlite::Error::SqlInputError { msg, .. } => msg,
            e => e.to_string(),
        })
    }
}

type Res<T> = Result<T, Error>;

/// the calling session's turns that are still in its context: from its last compaction on, all of them without one
struct Own<'a> {
    session: &'a str,
    from: i64,
}

// --- input ---------------------------------------------------------------

struct Input<'a>(Raw<'a>);

impl<'a> Input<'a> {
    fn get(&self, name: &str) -> Option<Raw<'a>> {
        self.0.get(name).filter(|v| !v.is_null())
    }

    fn on(&self, name: &str) -> bool {
        self.get(name).is_some_and(Raw::is_true)
    }

    fn int(&self, name: &str, min: i64) -> Res<Option<i64>> {
        let Some(v) = self.get(name) else { return Ok(None) };
        match v.num().filter(|n| n.fract() == 0.0 && *n >= min as f64) {
            Some(n) => Ok(Some(n as i64)),
            None => Err(format!("{name} must be an integer >= {min}").into()),
        }
    }

    /// None when it is missing or empty
    fn str(&self, name: &str) -> Res<Option<Cow<'a, str>>> {
        match self.get(name).map(|v| v.str().ok_or_else(|| Error(format!("{name} must be a string")))).transpose()? {
            Some(s) if s.is_empty() => Ok(None),
            s => Ok(s),
        }
    }

    /// the elements as strings; None when it is no list or an empty one
    fn list(&self, name: &str) -> Option<Vec<String>> {
        let items: Vec<String> = self.get(name)?.items().map(|v| v.str().map_or_else(|| v.to_json(), |s| s.into_owned())).collect();
        Some(items).filter(|v| !v.is_empty())
    }

    fn limit(&self, max: i64) -> Res<i64> {
        Ok(self.int("limit", 1)?.map_or(max, |n| n.min(max)))
    }
}

/// conditions of a WHERE clause and their values
#[derive(Default)]
struct Where {
    sql: Vec<String>,
    values: Vec<Value>,
}

impl Where {
    fn push(&mut self, sql: impl Into<String>, value: impl Into<Value>) {
        self.sql.push(sql.into());
        self.values.push(value.into());
    }

    fn one_of(&mut self, column: &str, values: Vec<String>) {
        self.sql.push(format!("{column} IN ({})", vec!["?"; values.len()].join(", ")));
        self.values.extend(values.into_iter().map(Value::from));
    }

    fn clause(&self) -> String {
        if self.sql.is_empty() { String::new() } else { format!("WHERE {}", self.sql.join(" AND ")) }
    }

    /// the filters list and search share
    fn sessions(&mut self, input: &Input, dates: &str) -> Res<()> {
        let [from, to, directory, source] = [input.str("fromDate")?, input.str("toDate")?, input.str("directory")?, input.str("source")?];
        if let Some(s) = source {
            self.push("s.source = ?", s.into_owned());
        }
        if let Some(d) = from {
            self.push(format!("{dates}.date >= ?"), d.into_owned());
        }
        if let Some(d) = to {
            self.push(format!("{dates}.date <= ?"), format!("{d}\u{ffff}"));
        }
        if let Some(d) = directory {
            let mut like = String::from("%");
            for c in d.chars() {
                if matches!(c, '\\' | '%' | '_') {
                    like.push('\\');
                }
                like.push(c);
            }
            self.push("s.directory LIKE ? ESCAPE '\\'", like + "%");
        }
        if !input.on("includeSubagents") {
            self.sql.push("s.parent_id IS NULL".into());
        }
        Ok(())
    }
}

fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// room for text in one answer: the last pieces are cut, but never below 256 characters
struct Budget(usize);

impl Budget {
    fn clip<'t>(&mut self, text: &'t str) -> Clip<'t> {
        let c = clip(text, self.0.max(256));
        self.0 = self.0.saturating_sub(c.len);
        c
    }
}

// --- reader --------------------------------------------------------------

/// a connection that stays open between calls, and what it knows about the turns to leave out
pub struct Reader {
    db: Connection,
    hidden: Arc<Hidden>,
    /// PRAGMA data_version the fields below belong to
    version: i64,
    windows: Vec<Window>,
    /// turn ids in the windows
    flagged: Vec<i64>,
    /// what `hidden` holds: the flagged turns or not, and which turns of the calling session
    state: (bool, Vec<i64>),
    /// what the temp views of sessions_query were made of
    views: Option<[Option<String>; 2]>,
}

impl Reader {
    pub fn open(path: &str) -> rusqlite::Result<Reader> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA query_only = 1")?;
        tune(&db, 16)?;
        db.set_prepared_statement_cache_capacity(32);
        let hidden = Arc::new(Hidden::default());
        func::register(&db, &hidden)?;
        Ok(Reader { db, hidden, version: -1, windows: Vec::new(), flagged: Vec::new(), state: (false, Vec::new()), views: None })
    }

    /// run a tool; the answer is a JSON object. All its reads see the index at one point in time
    pub fn call(&mut self, tool: &str, input: Raw, caller: Option<&str>) -> Res<Vec<u8>> {
        self.db.execute_batch("BEGIN")?;
        let out = self.refresh().and_then(|()| self.run(tool, &Input(input), caller));
        if !self.db.is_autocommit() {
            self.db.execute_batch("ROLLBACK")?;
        }
        out
    }

    fn run(&mut self, tool: &str, input: &Input, caller: Option<&str>) -> Res<Vec<u8>> {
        let mut out = Vec::with_capacity(4096);
        match tool {
            "sessions_list" => self.list(input, caller, &mut out)?,
            "sessions_search" => self.search(input, caller, &mut out)?,
            "sessions_read" => self.read(input, caller, &mut out)?,
            "sessions_query" => self.query(input, caller, &mut out)?,
            _ => return Err(format!("unknown tool: {tool}").into()),
        }
        Ok(out)
    }

    /// load the flag windows again if the index changed
    fn refresh(&mut self) -> Res<()> {
        let version = self.db.prepare_cached("PRAGMA data_version")?.query_row([], |r| r.get(0))?;
        if version == self.version {
            return Ok(());
        }
        self.windows = flagged::load(&self.db)?;
        self.flagged.clear();
        for w in &self.windows {
            self.flagged.extend(turn_ids(&self.db, &w.session, w.from, w.to)?);
        }
        self.flagged.sort_unstable();
        self.hidden.replace(self.flagged.iter().copied());
        self.state = (true, Vec::new());
        self.version = version;
        Ok(())
    }

    fn own<'c>(&self, input: &Input, caller: Option<&'c str>) -> Res<Option<Own<'c>>> {
        let Some(session) = caller.filter(|_| !input.on("includeCurrentSession")) else { return Ok(None) };
        let sql = "SELECT MAX(seq) FROM main.turns WHERE session_id = ? AND kind = 'compaction'";
        let from: Option<i64> = self.db.prepare_cached(sql)?.query_row([session], |r| r.get(0))?;
        Ok(Some(Own { session, from: from.unwrap_or(0) }))
    }

    /// sessions that are flagged from their first turn on with no end yet: nothing in them to show
    fn whole(&self, input: &Input) -> Option<String> {
        let whole: Vec<String> = self.windows.iter().filter(|w| w.from == 0 && w.to.is_none()).map(|w| literal(&w.session)).collect();
        (!whole.is_empty() && !input.on("includeFlagged")).then(|| whole.join(", "))
    }

    /// have `tardigrade_shown` leave out the flagged turns (unless asked for) and the caller's own
    fn hide(&mut self, input: &Input, own: Option<&Own>) -> Res<()> {
        let mine = match own {
            Some(o) => turn_ids(&self.db, o.session, o.from, None)?,
            None => Vec::new(),
        };
        let state = (!input.on("includeFlagged"), mine);
        if state != self.state {
            self.hidden.replace(self.flagged.iter().filter(|_| state.0).chain(&state.1).copied());
            self.state = state;
        }
        Ok(())
    }

    fn count(&self, sql: &str, values: &[Value], more: &[&dyn ToSql]) -> Res<i64> {
        let all = values.iter().map(|v| v as &dyn ToSql).chain(more.iter().copied());
        Ok(self.db.prepare_cached(sql)?.query_row(params_from_iter(all), |r| r.get(0))?)
    }

    // --- list ------------------------------------------------------------

    fn list(&self, input: &Input, caller: Option<&str>, out: &mut Vec<u8>) -> Res<()> {
        let mut w = Where::default();
        w.sessions(input, "s")?;
        let count = |w: &Where, extra: &str| {
            self.count(&format!("SELECT COUNT(*) FROM main.sessions s WHERE {}", [&w.sql[..], &[extra.into()]].concat().join(" AND ")), &w.values, &[])
        };
        // the calling session while all of it is still in its context: nothing in there to find
        let own = self.own(input, caller)?.filter(|o| o.from == 0);
        let mut skipped = 0;
        if let Some(o) = &own {
            skipped = count(&w, &format!("s.session_id = {}", literal(o.session)))?;
            w.push("s.session_id != ?", o.session.to_owned());
        }
        let mut flagged = 0;
        if let Some(whole) = self.whole(input) {
            flagged = count(&w, &format!("s.session_id IN ({whole})"))?;
            w.sql.push(format!("s.session_id NOT IN ({whole})"));
        }
        let total = count(&w, "1")?;
        let cursor = input.int("cursor", 0)?.unwrap_or(0);
        let limit = input.limit(MAX_LIST)?;
        // newest first: the recent past is what gets asked about most
        let order = if input.get("order").and_then(Raw::str).as_deref() == Some("asc") { "ASC" } else { "DESC" };
        let sql = format!(
            "SELECT session_index, session_id, source, date, title, directory, agent, parent_id, turn_count, preview
             FROM main.sessions s {} ORDER BY ts {order} LIMIT ? OFFSET ?",
            w.clause()
        );
        w.values.extend([limit.into(), cursor.into()]);
        let mut o = Obj::new(out);
        o.int("totalSessions", total);
        let mut n = 0;
        let list = o.key("sessions");
        list.push(b'[');
        let mut q = self.db.prepare_cached(&sql)?;
        let mut rows = q.query(params_from_iter(&w.values))?;
        while let Some(r) = rows.next()? {
            if n > 0 {
                list.push(b',');
            }
            n += 1;
            let mut s = Obj::new(list);
            for (i, name) in ["sessionIndex", "sessionId", "source", "date", "title", "directory", "agent", "parentId", "turnCount", "preview"].iter().enumerate() {
                value(r.get_ref(i)?, s.key(name));
            }
            s.end();
        }
        list.push(b']');
        match cursor + n {
            next if next < total => o.int("nextCursor", next),
            _ => o.opt("nextCursor", None),
        }
        if let Some(own) = own.filter(|_| skipped > 0) {
            let mut s = Obj::new(o.key("skippedOwn"));
            s.str("sessionId", own.session);
            s.end();
        }
        if flagged > 0 {
            let mut s = Obj::new(o.key("skippedFlagged"));
            s.int("sessions", flagged);
            s.end();
        }
        o.end();
        Ok(())
    }

    // --- search ----------------------------------------------------------

    fn search(&mut self, input: &Input, caller: Option<&str>, out: &mut Vec<u8>) -> Res<()> {
        let query = input.str("query")?.ok_or("query is required")?;
        if js::len16(&query) > MAX_QUERY {
            return Err(format!("query exceeds maxQueryChars {MAX_QUERY}").into());
        }
        let mut w = Where::default();
        w.push("turns_fts MATCH ?", query.to_string());
        w.sessions(input, "t")?;
        if let Some(ids) = input.list("sessionIds") {
            w.one_of("t.session_id", ids);
        }
        if let Some(role) = input.str("role")? {
            w.push("t.role = ?", role.into_owned());
        }
        let kinds: Vec<String> = input.list("kinds").unwrap_or_default().into_iter().filter(|k| KINDS.contains(&k.as_str())).collect();
        if !kinds.is_empty() {
            w.one_of("t.kind", kinds);
        }
        let limit = input.limit(MAX_HITS)?;
        let own = self.own(input, caller)?;
        self.hide(input, own.as_ref())?;
        // CROSS JOIN: FTS5 hands out the matches best first, and the other tables are only read for those that are shown
        let from = format!(
            "FROM main.turns_fts CROSS JOIN main.turns t ON t.id = turns_fts.rowid CROSS JOIN main.sessions s ON s.session_id = t.session_id WHERE {}",
            w.sql.join(" AND ")
        );
        let sql = format!(
            "SELECT t.session_id, t.source, t.session_index, s.title, t.date, t.seq, t.role, t.kind, t.tool, t.model, turns_fts.rank,
               snippet(turns_fts, 0, '[', ']', '...', {SNIPPET_TOKENS})
             {from} AND tardigrade_shown(turns_fts.rowid) ORDER BY turns_fts.rank LIMIT ?"
        );
        w.values.push((limit + 1).into());
        let mut hits = Vec::new();
        let mut rewritten = None;
        if let Err(e) = self.hits(&sql, &w.values, limit, &mut hits) {
            // models keep sending bare `flake.nix` / `accept-dns`: try once more with every bare term quoted
            let quoted = quote_bare_terms(&query);
            w.values[0] = quoted.clone().into();
            hits.clear();
            if quoted == *query || self.hits(&sql, &w.values, limit, &mut hits).is_err() {
                return Err(
                    format!("FTS5 query error: {}. Quote terms containing '-', '.', '/', ':' or other punctuation, e.g. \"accept-dns\" OR \"flake.nix\"", e.0).into()
                );
            }
            rewritten = Some(quoted);
        }
        w.values.pop();

        let mut o = Obj::new(out);
        if let Some(q) = &rewritten {
            o.str("rewrittenQuery", q);
        }
        o.key("hits").append(&mut hits);
        // the matches left out are only counted: in the parts of the index where they are
        let mine = &self.state.1;
        if let (Some(own), Some(lo), Some(hi)) = (&own, mine.iter().min(), mine.iter().max()) {
            let sql = format!("SELECT COUNT(*) {from} AND turns_fts.rowid BETWEEN ? AND ? AND t.session_id = ? AND t.seq >= ?");
            let n = self.count(&sql, &w.values, &[lo, hi, &own.session, &own.from])?;
            if n > 0 {
                let mut s = Obj::new(o.key("skippedOwn"));
                s.str("sessionId", own.session);
                s.int("fromSeq", own.from);
                s.int("hits", n);
                s.end();
            }
        }
        if !input.on("includeFlagged") && !self.flagged.is_empty() {
            let mine: BTreeSet<i64> = mine.iter().copied().collect();
            let mut n = 0;
            for (lo, hi) in spans(&self.flagged) {
                let sql = format!("SELECT turns_fts.rowid {from} AND turns_fts.rowid BETWEEN ? AND ?");
                let mut q = self.db.prepare_cached(&sql)?;
                let values = w.values.iter().map(|v| v as &dyn ToSql).chain([&lo as &dyn ToSql, &hi]);
                for id in q.query_map(params_from_iter(values), |r| r.get::<_, i64>(0))? {
                    let id = id?;
                    n += i64::from(self.flagged.binary_search(&id).is_ok() && !mine.contains(&id));
                }
            }
            if n > 0 {
                let mut s = Obj::new(o.key("skippedFlagged"));
                s.int("hits", n);
                s.end();
            }
        }
        o.end();
        Ok(())
    }

    /// run the search and write `[hits],"more":...`
    fn hits(&self, sql: &str, values: &[Value], limit: i64, out: &mut Vec<u8>) -> Res<()> {
        let mut q = self.db.prepare_cached(sql)?;
        let mut rows = q.query(params_from_iter(values))?;
        let (mut n, mut budget) = (0, Budget(MAX_RECORD));
        out.push(b'[');
        while let Some(r) = rows.next()? {
            n += 1;
            if n > limit {
                break;
            }
            if n > 1 {
                out.push(b',');
            }
            let snippet = budget.clip(r.get_ref(11)?.as_str_or_null().map_err(rusqlite::Error::from)?.unwrap_or_default());
            let mut h = Obj::new(out);
            for (i, name) in ["sessionId", "source", "sessionIndex", "title", "date", "seq", "role", "kind"].iter().enumerate() {
                value(r.get_ref(i)?, h.key(name));
            }
            optional(r, 8, "tool", &mut h)?;
            optional(r, 9, "model", &mut h)?;
            h.num("score", round(r.get::<_, f64>(10)? * 100.0) / 100.0);
            snippet.quote(h.key("snippet"));
            if snippet.cut {
                h.bool("truncated", true);
            }
            h.end();
        }
        out.extend_from_slice(b"],\"more\":");
        out.extend_from_slice(if n > limit { b"true" } else { b"false" });
        Ok(())
    }

    // --- read ------------------------------------------------------------

    fn read(&self, input: &Input, caller: Option<&str>, out: &mut Vec<u8>) -> Res<()> {
        let session = input.str("sessionId")?.ok_or("sessionId is required")?;
        let mut o = Obj::new(out);
        let sql = "SELECT session_id, source, session_index, date, title, directory, agent, parent_id, turn_count FROM main.sessions WHERE session_id = ?";
        let count: Option<i64> = self
            .db
            .prepare_cached(sql)?
            .query_row([&session], |r| {
                for (i, name) in ["sessionId", "source", "sessionIndex", "date", "title", "directory", "agent", "parentId", "turnCount"].iter().enumerate() {
                    value(r.get_ref(i)?, o.key(name));
                }
                r.get(8)
            })
            .optional()?;
        let count = count.ok_or_else(|| format!("unknown sessionId: {session} (use sessions_list or sessions_search to find ids)"))?;
        let from = input.int("fromSeq", 0)?.unwrap_or(0);
        let to = input.int("toSeq", 0)?.unwrap_or(count);
        // reading itself: the turns since its last compaction are in the caller's context already
        let own = if caller == Some(&*session) { self.own(input, caller)? } else { None };
        let up_to = own.as_ref().map_or(to, |o| to.min(o.from - 1));
        let limit = input.limit(MAX_TURNS)?;
        let mut w = Where::default();
        w.push("session_id = ?", session.to_string());
        w.push("seq >= ?", from);
        w.push("seq <= ?", up_to);
        if let Some(kinds) = input.list("kinds") {
            w.one_of("kind", kinds);
        }
        // the turns run right after a safeguards flag are skipped, the windows say where
        let windows: Vec<&Window> = self.windows.iter().filter(|w| w.session == session && !input.on("includeFlagged")).collect();
        for f in &windows {
            w.sql.push(match f.to {
                Some(to) => format!("NOT (seq >= {} AND seq < {to})", f.from),
                None => format!("seq < {}", f.from),
            });
        }
        let sql = format!("SELECT seq, date, role, kind, tool, model, content FROM main.turns WHERE {} ORDER BY seq LIMIT ?", w.sql.join(" AND "));
        w.values.push((limit + 1).into());
        let mut q = self.db.prepare_cached(&sql)?;
        let mut rows = q.query(params_from_iter(&w.values))?;
        let (mut n, mut budget) = (0, Budget(MAX_RECORD));
        let list = o.key("turns");
        list.push(b'[');
        while let Some(r) = rows.next()? {
            n += 1;
            if n > limit {
                break;
            }
            if n > 1 {
                list.push(b',');
            }
            let content = budget.clip(r.get_ref(6)?.as_str_or_null().map_err(rusqlite::Error::from)?.unwrap_or_default());
            let mut t = Obj::new(list);
            for (i, name) in ["seq", "date", "role", "kind"].iter().enumerate() {
                value(r.get_ref(i)?, t.key(name));
            }
            optional(r, 4, "tool", &mut t)?;
            optional(r, 5, "model", &mut t)?;
            content.quote(t.key("content"));
            if content.cut {
                t.bool("truncated", true);
            }
            t.end();
        }
        list.push(b']');
        o.bool("more", n > limit);
        if let Some(own) = own.filter(|o| to >= o.from) {
            let mut s = Obj::new(o.key("skippedOwn"));
            s.int("fromSeq", own.from);
            s.end();
        }
        let gaps: Vec<_> = windows.into_iter().filter(|w| w.from <= up_to && w.to.is_none_or(|to| to > from)).collect();
        if !gaps.is_empty() {
            let mut s = Obj::new(o.key("skippedFlagged"));
            let list = s.key("windows");
            for (i, w) in gaps.iter().enumerate() {
                list.push(if i == 0 { b'[' } else { b',' });
                let mut g = Obj::new(list);
                g.int("fromSeq", w.from);
                match w.to {
                    Some(to) => g.int("toSeq", to),
                    None => g.opt("toSeq", None),
                }
                g.end();
            }
            list.push(b']');
            s.end();
        }
        o.end();
        Ok(())
    }

    // --- query -----------------------------------------------------------

    fn query(&mut self, input: &Input, caller: Option<&str>, out: &mut Vec<u8>) -> Res<()> {
        let sql = input.str("sql")?.unwrap_or_default();
        let sql = js::trim(&sql);
        if sql.is_empty() {
            return Err("sql is required".into());
        }
        if js::len16(sql) > MAX_QUERY {
            return Err(format!("sql exceeds maxQueryChars {MAX_QUERY}").into());
        }
        let word = sql.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').map_or(sql, |i| &sql[..i]);
        if !word.eq_ignore_ascii_case("select") && !word.eq_ignore_ascii_case("with") {
            return Err("only read-only SELECT or WITH queries are allowed".into());
        }
        let own = self.own(input, caller)?;
        self.hide(input, own.as_ref())?;
        self.make_views(input, own.as_ref())?;
        // the first statement, whatever comes after it
        let mut batch = Batch::new(&self.db, sql);
        let Some(mut q) = batch.next()? else { return Err("sql is required".into()) };
        let names: Vec<String> = q.column_names().map(str::to_owned).collect();
        let mut columns: Vec<(Cow<str>, usize)> = names.iter().enumerate().map(|(i, n)| (Cow::Borrowed(n.as_str()), i)).collect();
        js::order_keys(&mut columns);
        let (mut n, mut list) = (0, Vec::new());
        let mut rows = q.raw_query();
        while let Some(r) = rows.next()? {
            n += 1;
            if n > MAX_ROWS {
                break;
            }
            // what is behind the limit gets cut anyway: 32768 characters are at most three times as many bytes
            if list.len() > 3 * MAX_RECORD {
                continue;
            }
            if n > 1 {
                list.push(b',');
            }
            let mut row = Obj::new(&mut list);
            for (name, i) in &columns {
                value(r.get_ref(*i)?, row.key(name));
            }
            row.end();
        }
        drop(rows);
        let mut text = Vec::with_capacity(list.len() + 256);
        let mut t = Obj::new(&mut text);
        let head = t.key("columns");
        head.push(b'[');
        for (i, (name, _)) in columns.iter().enumerate().filter(|_| n > 0) {
            if i > 0 {
                head.push(b',');
            }
            js::quote(name, head);
        }
        head.push(b']');
        let rows = t.key("rows");
        rows.push(b'[');
        rows.append(&mut list);
        rows.push(b']');
        t.end();
        let text = js::into_string(text);
        let c = clip(&text, MAX_RECORD);
        let mut o = Obj::new(out);
        c.quote(o.key("text"));
        o.bool("truncated", c.cut);
        o.bool("moreRows", n > MAX_ROWS);
        if let Some(own) = own {
            let mut s = Obj::new(o.key("skippedOwn"));
            s.str("sessionId", own.session);
            s.int("fromSeq", own.from);
            s.end();
        }
        if !input.on("includeFlagged") && !self.flagged.is_empty() {
            let mut s = Obj::new(o.key("skippedFlagged"));
            s.int("turns", self.flagged.len() as i64);
            s.end();
        }
        o.end();
        Ok(())
    }

    /// `turns` and `sessions` without what is left out. Temp views win over the tables of the same name, on this
    /// connection only; main.turns and main.sessions have everything
    fn make_views(&mut self, input: &Input, own: Option<&Own>) -> Res<()> {
        let flagged = !input.on("includeFlagged") && !self.flagged.is_empty();
        let turns = (flagged || own.is_some()).then(|| "SELECT * FROM main.turns t WHERE tardigrade_shown(t.id)".to_owned());
        let mut keep: Vec<String> = Vec::new();
        keep.extend(own.filter(|o| o.from == 0).map(|o| format!("session_id != {}", literal(o.session))));
        keep.extend(self.whole(input).map(|w| format!("session_id NOT IN ({w})")));
        let sessions = (!keep.is_empty()).then(|| format!("SELECT * FROM main.sessions WHERE {}", keep.join(" AND ")));
        let views = Some([turns, sessions]);
        if views == self.views {
            return Ok(());
        }
        // the transaction of this call is rolled back, and views with it: made outside
        self.db.execute_batch("ROLLBACK; PRAGMA query_only = 0")?;
        self.views = None;
        for (name, sql) in ["turns", "sessions"].iter().zip(views.iter().flatten()) {
            self.db.execute_batch(&format!("DROP VIEW IF EXISTS temp.{name}"))?;
            if let Some(sql) = sql {
                self.db.execute_batch(&format!("CREATE TEMP VIEW {name} AS {sql}"))?;
            }
        }
        self.db.execute_batch("PRAGMA query_only = 1; BEGIN")?;
        self.views = views;
        // the index may have moved on in between
        let version = self.version;
        self.refresh()?;
        if version != self.version { self.hide(input, own) } else { Ok(()) }
    }
}

/// a few ids of one session, from the index alone
fn turn_ids(db: &Connection, session: &str, from: i64, to: Option<i64>) -> Res<Vec<i64>> {
    let mut q = db.prepare_cached("SELECT id FROM main.turns WHERE session_id = ? AND seq >= ? AND seq < ?")?;
    let rows = q.query_map((session, from, to.unwrap_or(i64::MAX)), |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// sorted ids as a few ranges: FTS5 then reads only those parts of its lists
fn spans(ids: &[i64]) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    for &id in ids {
        match out.last_mut() {
            Some(last) if id - last.1 <= 1_000 => last.1 = id,
            _ => out.push((id, id)),
        }
    }
    out
}

fn value(v: ValueRef, out: &mut Vec<u8>) {
    match v {
        ValueRef::Null => out.extend_from_slice(b"null"),
        ValueRef::Integer(n) => js::number(n as f64, out),
        ValueRef::Real(n) => js::number(n, out),
        ValueRef::Text(t) => match std::str::from_utf8(t) {
            // no answer shows more than this of one value
            Ok(t) => clip(t, MAX_RECORD + 1).quote(out),
            Err(_) => clip(&String::from_utf8_lossy(t), MAX_RECORD + 1).quote(out),
        },
        // a Uint8Array
        ValueRef::Blob(b) => {
            let mut o = Obj::new(out);
            for (i, b) in b.iter().take(MAX_RECORD).enumerate() {
                o.int(&i.to_string(), i64::from(*b));
            }
            o.end();
        }
    }
}

fn optional(r: &Row, i: usize, name: &str, o: &mut Obj) -> Res<()> {
    if let Some(s) = r.get_ref(i)?.as_str_or_null().map_err(rusqlite::Error::from)?.filter(|s| !s.is_empty()) {
        o.str(name, s);
    }
    Ok(())
}

/// Math.round
fn round(x: f64) -> f64 {
    let down = x.floor();
    if x - down >= 0.5 { down + 1.0 } else { down }
}

/// quote every term that is not an operator, a quoted phrase or a prefix* term
pub fn quote_bare_terms(q: &str) -> String {
    // the operators are words too
    static PLAIN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[\p{L}\p{N}_]+\*?$").unwrap());
    let mut out: Vec<Cow<str>> = Vec::new();
    let mut rest = q.trim_start_matches(js::is_space);
    while !rest.is_empty() {
        let phrase = phrase_len(rest);
        let len = phrase.unwrap_or_else(|| rest.find(js::is_space).unwrap_or(rest.len()));
        let (term, tail) = rest.split_at(len);
        rest = tail.trim_start_matches(js::is_space);
        let word = term.strip_suffix('*').unwrap_or(term);
        let keep = term.starts_with('"') || PLAIN.is_match(term) || term.chars().all(|c| matches!(c, '(' | ')'));
        out.push(if keep { term.into() } else { format!("\"{}\"{}", word.replace('"', "\"\""), &term[word.len()..]).into() });
    }
    out.join(" ")
}

/// length of `"..."` at the start, with "" for a quote inside
fn phrase_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 1;
    if b.first() != Some(&b'"') {
        return None;
    }
    // /"(?:[^"]|"")*"/ is greedy: an odd quote ends it
    loop {
        i += memchr::memchr(b'"', b.get(i..)?)? + 1;
        if b.get(i) != Some(&b'"') {
            return Some(i);
        }
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_terms_get_quoted() {
        for (q, want) in [
            ("flake.nix", "\"flake.nix\""),
            ("accept-dns AND \"a b\" foo* привіт", "\"accept-dns\" AND \"a b\" foo* привіт"),
            ("a.b* (x OR y)", "\"a.b\"* \"(x\" OR \"y)\""),
            ("( a )", "( a )"),
            ("say \"a \"\"b\"\" c\" 5\"", "say \"a \"\"b\"\" c\" \"5\"\"\""),
        ] {
            assert_eq!(quote_bare_terms(q), want);
        }
    }

    #[test]
    fn rounds_like_javascript() {
        for (x, want) in [(-2.5, -2.0), (-2.51, -3.0), (2.5, 3.0), (0.499_999_999_999_999_94, 0.0), (7.0, 7.0)] {
            assert_eq!(round(x), want);
        }
    }

    #[test]
    fn near_ids_become_one_range() {
        assert_eq!(spans(&[1, 2, 900, 1900, 2901, 2902]), [(1, 1900), (2901, 2902)]);
    }
}
