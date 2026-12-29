//! Turns that ran right after a safeguards flag. When Claude's safeguards block a reply, T3 code continues the
//! thread on another model: a new session that opens with a "Context handoff" (the whole thread, flagged part
//! included) and runs "Continue where you left off.". Those turns repeat what got flagged, so a session that
//! reads them back gets flagged too. The tools leave them out unless includeFlagged is set.
//!
//! A window opens at a flag: an error turn with the safeguards text (from the first turn of the message it
//! belongs to), or a handoff that carries such a failed run. It closes at the next message the user wrote.
//! Windows live in the `flagged` table, kept current by looking at the turns added since meta flag_scan_id.

use crate::indexer::Metas;
use crate::js;
use crate::store::Res;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;

const HANDOFF: &str = "Context handoff (";
/// what T3 code's fallback sends; never a message of the user's own
const RESUME: &str = "Continue where you left off.";
const SCAN_ID: &str = "flag_scan_id";

fn contains_nocase(text: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    let first = n[0];
    memchr::memchr2_iter(first, first.to_ascii_uppercase(), text.as_bytes()).any(|i| text.as_bytes()[i..].get(..n.len()).is_some_and(|w| w.eq_ignore_ascii_case(n)))
}

/// the text of a provider error that is a safety block: Claude Code's safeguards wordings and older ones
pub fn is_safeguard_error(text: &str) -> bool {
    ["safeguard", "content filtering policy", "usage policy"].iter().any(|n| contains_nocase(text, n))
}

/// a handoff that carries a run which failed on a safety block: T3 code writes the failed run as an item line
/// `[Historical assistant; error; ...; run-status=failed]` with the error on the next one. Quotes of the error
/// inside tool output don't start a line like this
pub fn handoff_carries_flag(content: &str) -> bool {
    if !content.starts_with(HANDOFF) {
        return false;
    }
    let mut lines = content.split('\n').peekable();
    while let Some(line) = lines.next() {
        if let Some((_, rest)) = line.strip_prefix("[Historical assistant; error;").and_then(|l| l.split_once(']'))
            && (is_safeguard_error(rest) || lines.peek().is_some_and(|next| is_safeguard_error(next)))
        {
            return true;
        }
    }
    false
}

#[derive(Clone, PartialEq, Debug)]
pub struct Window {
    pub session: String,
    pub from: i64,
    /// first turn after the window (the user's next message); None = to the end, still open
    pub to: Option<i64>,
}

/// the windows of one session, recomputed from its turns
fn session_windows(db: &Connection, session: &str) -> Res<Vec<Window>> {
    let mut q = db.prepare_cached(
        "SELECT seq, role, kind, msg_id, CASE WHEN kind = 'error' OR (role = 'user' AND kind = 'text') THEN content END
         FROM turns WHERE session_id = ? ORDER BY seq",
    )?;
    let mut rows = q.query([session])?;
    let mut first_of: HashMap<String, i64> = HashMap::new();
    let (mut out, mut open) = (Vec::new(), None);
    while let Some(r) = rows.next()? {
        let seq: i64 = r.get(0)?;
        let first = *first_of.entry(r.get(3)?).or_insert(seq);
        let Some(content) = r.get_ref(4)?.as_str_or_null()? else { continue };
        let error = r.get_ref(2)?.as_str()? == "error";
        let user = r.get_ref(1)?.as_str()? == "user" && r.get_ref(2)?.as_str()? == "text";
        let handoff = user && content.starts_with(HANDOFF);
        if if error { is_safeguard_error(content) } else { handoff && handoff_carries_flag(content) } {
            // Claude Code logs the error text twice (a text block and the error), opencode on the message's last part
            open.get_or_insert(if error { first } else { seq });
        } else if let Some(from) = open
            && user
            && !handoff
            && js::trim(content) != RESUME
        {
            out.push(Window { session: session.to_owned(), from, to: Some(seq) });
            open = None;
        }
    }
    if let Some(from) = open {
        out.push(Window { session: session.to_owned(), from, to: None });
    }
    Ok(out)
}

const CANDIDATES: &str = "(kind = 'error' AND (content LIKE '%safeguard%' OR content LIKE '%content filtering policy%' OR content LIKE '%usage policy%'))
  OR (role = 'user' AND kind = 'text' AND substr(content, 1, 17) = 'Context handoff (' AND content LIKE '%[Historical assistant; error;%')";

/// a bare MAX(id) is a lookup on the rowid; wrapped in anything it turns into a scan of every turn
pub fn max_turn(db: &Connection) -> Res<i64> {
    Ok(db.prepare_cached("SELECT MAX(id) FROM turns")?.query_row([], |r| r.get::<_, Option<i64>>(0))?.unwrap_or(0))
}

pub fn pending(meta: &Metas, max: i64) -> bool {
    meta.num(SCAN_ID) != max
}

/// bring the flagged table up to date with the turns added since the last scan; call inside the sync transaction
pub fn scan(db: &Connection, meta: &mut Metas) -> Res<()> {
    let max = max_turn(db)?;
    let mut from = meta.num(SCAN_ID);
    if max == from {
        return Ok(());
    }
    if max < from {
        // the newest turns are gone (a dropped session): nothing new. Ids never come back (AUTOINCREMENT)
        // unless the turns table was built anew, then its counter is below the mark: look at everything again
        let used: Option<i64> = db.query_row("SELECT seq FROM sqlite_sequence WHERE name = 'turns'", [], |r| r.get(0)).optional()?;
        if used.unwrap_or(0) >= from {
            return Ok(());
        }
        db.execute("DELETE FROM flagged", [])?;
        from = 0;
    }
    let mut ids: Vec<String> = Vec::new();
    for sql in [
        // by id: with DISTINCT or without the + SQLite walks all turns, in order of session
        &format!("SELECT session_id FROM turns NOT INDEXED WHERE id > ? AND ({CANDIDATES})"),
        // an open window closes when the user writes again
        "SELECT session_id FROM turns NOT INDEXED WHERE id > ? AND +session_id IN (SELECT session_id FROM flagged WHERE to_seq IS NULL)",
    ] {
        let mut q = db.prepare_cached(sql)?;
        let mut rows = q.query([from])?;
        while let Some(r) = rows.next()? {
            let id = r.get_ref(0)?.as_str()?;
            if !ids.iter().any(|i| i == id) {
                ids.push(id.to_owned());
            }
        }
    }
    for id in &ids {
        db.execute("DELETE FROM flagged WHERE session_id = ?", [id])?;
        for w in session_windows(db, id)? {
            db.execute("INSERT INTO flagged (session_id, from_seq, to_seq) VALUES (?, ?, ?)", params![w.session, w.from, w.to])?;
        }
    }
    meta.set(db, SCAN_ID, &max.to_string())
}

/// every window; [] on an index the scan never ran on
pub fn load(db: &Connection) -> Res<Vec<Window>> {
    let mut q = db.prepare_cached("SELECT session_id, from_seq, to_seq FROM main.flagged ORDER BY session_id, from_seq")?;
    let rows = q.query_map([], |r| Ok(Window { session: r.get(0)?, from: r.get(1)?, to: r.get(2)? }))?;
    Ok(rows.collect::<Result<_, _>>()?)
}
