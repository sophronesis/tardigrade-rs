//! Commands typed in zsh, source "shell/zsh": one session per day, one turn (kind "shell") per command,
//! credentials taken out (redact.rs). Merged from atuin (exact time, cwd, exit code, duration, host),
//! .fullhistory ("<pid> <iso time> <command>" lines from a preexec hook) and .zsh_history (commands found in
//! neither; without a time they get that of the command before them).
//!
//! A mirror, not a log: every import reads all three files again, and a day is written again when it comes out
//! differently. Opt-in, and turning it on or off is still up to the TypeScript version (bin/tardigrade-shell).

use super::redact::{Cache as Redacted, Clean};
use crate::indexer::{Look as Now, Metas};
use crate::js::{self, blank, clip, is_space};
use crate::opts::Opts;
use crate::store::{Meta, Res, Turn, Writer};
use crate::util::{IdMap, bun_hash, exists, fmt_date, hash64, par_map, parse_iso, stamp_of};
use rusqlite::{Connection, OpenFlags};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

const SHELL: &str = "shell/zsh";
/// set = the source is on; holds the program names found at import
const ENABLED: &str = "shell/zsh:enabled";
const FILE: &str = "shell/zsh:file";
const DAY: &str = "shell/zsh:day:";

/// path and stamp of the history files; None while the source is off
pub type Look = Option<Vec<(String, Option<String>)>>;

#[derive(Default)]
pub struct Cache {
    redacted: Redacted,
}

pub fn look(o: &Opts, meta: &Metas) -> Look {
    meta.get(ENABLED)?;
    let wal = format!("{}-wal", o.atuin_db);
    Some([&o.atuin_db, &wal, &o.full_history, &o.zsh_history].map(|p| (p.clone(), stamp_of(p))).to_vec())
}

fn changed(now: &Now, meta: &Metas) -> Vec<(String, String)> {
    let files = now.shell.iter().flatten().filter_map(|(p, s)| Some((format!("{FILE}:{p}"), s.clone()?)));
    files.filter(|(key, stamp)| meta.get(key) != Some(stamp)).collect()
}

pub fn pending(now: &Now, meta: &Metas) -> bool {
    !changed(now, meta).is_empty()
}

// --- readers -------------------------------------------------------------

/// what atuin knows about a command
struct Run {
    cwd: String,
    exit: i64,
    ms: i64,
    host: String,
}

/// a command as one of the files has it
struct Entry<'a> {
    /// 0 = the file has no time for it
    ts: i64,
    text: Cow<'a, str>,
    /// hash of `key`
    key: u64,
}

fn read_atuin(path: &str) -> Res<Vec<(i64, String, Run)>> {
    if !exists(path) {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.pragma_update(None, "mmap_size", 1 << 30)?;
    // `atuin import` rows have cwd "unknown" and the time of the import: the history files know better
    let mut q = db.prepare(
        "SELECT timestamp / 1000000, command, cwd, exit, duration / 1000000, hostname FROM history
         WHERE deleted_at IS NULL AND cwd NOT IN ('', 'unknown') ORDER BY timestamp",
    )?;
    let rows = q.query_map([], |r| {
        let host = r.get_ref(5)?.as_str()?.split(':').next().unwrap_or_default().to_owned();
        Ok((r.get(0)?, r.get(1)?, Run { cwd: r.get(2)?, exit: r.get(3)?, ms: r.get(4)?, host }))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// "<pid> 2026-12-29T12:00:00+0100 " in front of every command: start, end and time
fn headers(b: &[u8]) -> Vec<(usize, usize, Option<f64>)> {
    const LAYOUT: &[u8] = b" 0000-00-00T00:00:00+0000";
    let mut out = Vec::with_capacity(b.len() / 80);
    for t in memchr::memchr_iter(b'T', b) {
        let Some(at) = t.checked_sub(11) else { continue };
        let Some(h) = b.get(at..at + LAYOUT.len()) else { continue };
        let fits = h.iter().zip(LAYOUT).all(|(c, l)| match l {
            b'0' => c.is_ascii_digit(),
            b'+' => matches!(c, b'+' | b'-'),
            l => c == l,
        });
        let pid = if fits { b[..at].iter().rev().take_while(|c| c.is_ascii_digit()).count() } else { 0 };
        if pid > 0 {
            let mut iso = [b':'; 25];
            iso[..22].copy_from_slice(&h[1..23]);
            iso[23..].copy_from_slice(&h[23..]);
            out.push((at - pid, at + LAYOUT.len(), std::str::from_utf8(&iso).ok().and_then(parse_iso)));
        }
    }
    out
}

/// a command can span lines, and one with \c in it swallowed the newline after it
fn full_history(all: &str) -> Vec<Entry<'_>> {
    let heads = headers(all.as_bytes());
    let ends = heads.iter().skip(1).map(|h| h.0).chain([all.len()]);
    let texts = heads.iter().zip(ends).filter_map(|(&(_, from, ts), to)| {
        let text = all.get(from..to)?;
        let text = text.strip_prefix(' ').unwrap_or(text);
        Some((ts? as i64, Cow::Borrowed(text.strip_suffix('\n').unwrap_or(text))))
    });
    typed(texts)
}

/// zsh "metafies" its file: 0x83 marks the next byte as xor 32 (any non-ascii text has such bytes)
fn unmetafy(raw: Vec<u8>) -> String {
    if memchr::memchr(0x83, &raw).is_none() {
        return js::into_string(raw);
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut it = raw.iter();
    while let Some(&b) = it.next() {
        out.push(if b == 0x83 { it.next().unwrap_or(&0) ^ 32 } else { b });
    }
    js::into_string(out)
}

fn zsh_history(all: &str) -> Vec<Entry<'_>> {
    // a newline inside a command has a backslash in front
    let ends = memchr::memchr_iter(b'\n', all.as_bytes()).filter(|&i| i == 0 || all.as_bytes()[i - 1] != b'\\').chain([all.len()]);
    let mut start = 0;
    typed(ends.map(|end| {
        let entry = &all[start..end];
        start = end + 1;
        // ": <time>:<duration>;<command>" with EXTENDED_HISTORY
        let timed = entry.strip_prefix(": ").and_then(|r| {
            let (ts, r) = r.split_once(':')?;
            let (ms, cmd) = r.split_once(';')?;
            let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
            (digits(ts) && digits(ms)).then(|| Some((ts.parse::<i64>().ok()? * 1000, cmd)))?
        });
        let (ts, cmd) = timed.unwrap_or((0, entry));
        (ts, if cmd.contains("\\\n") { Cow::Owned(cmd.replace("\\\n", "\n")) } else { Cow::Borrowed(cmd) })
    }))
}

/// longer ones are pasted files; the redaction rules are not all linear
const MAX_CHARS: usize = 20_000;

/// what the user typed and did not want to keep out of the history (a leading space means that)
fn typed<'a>(cmds: impl Iterator<Item = (i64, Cow<'a, str>)>) -> Vec<Entry<'a>> {
    let mut scratch = String::new();
    let mut entry = |(ts, text): (i64, Cow<'a, str>)| {
        if text.starts_with(' ') || blank(&text) {
            return None;
        }
        let cut = (text.len() > MAX_CHARS).then(|| clip(&text, MAX_CHARS)).filter(|c| c.cut).map(|c| format!("{} [cut]", c.stored()));
        let text = cut.map_or(text, Cow::Owned);
        key(&text, &mut scratch);
        Some(Entry { ts, key: hash64(scratch.as_bytes()), text })
    };
    cmds.filter_map(&mut entry).collect()
}

/// The preexec hook's `echo` turned \n, \t, \x1b... into what they stand for, so compare without them and
/// without whitespace
fn key(cmd: &str, out: &mut String) {
    let b = cmd.as_bytes();
    let junk = |c: char| is_space(c) || c == '\\' || c < ' ' || c == '\x7f';
    out.clear();
    let (mut i, mut kept) = (0, 0);
    while i < b.len() {
        if matches!(b[i], b'!'..=b'[' | b']'..=b'~') {
            i += 1;
            continue;
        }
        let Some(c) = cmd[i..].chars().next() else { break };
        if !junk(c) {
            i += c.len_utf8();
            continue;
        }
        out.push_str(&cmd[kept..i]);
        let escape = if c == '\\' { escape_len(&b[i..]) } else { 0 };
        i += if escape > 0 { escape } else { cmd[i..].find(|c| !junk(c)).unwrap_or(cmd.len() - i) };
        kept = i;
    }
    out.push_str(&cmd[kept..]);
}

/// length of an escape `echo` knows, at a backslash
fn escape_len(b: &[u8]) -> usize {
    let run = |max: usize, ok: fn(&u8) -> bool| b.iter().skip(2).take(max).take_while(|c| ok(c)).count();
    match b.get(1) {
        Some(b'x') => match run(2, u8::is_ascii_hexdigit) {
            0 => 0,
            n => 2 + n,
        },
        Some(b'0') => 2 + run(3, |c| matches!(c, b'0'..=b'7')),
        Some(b'u') if run(4, u8::is_ascii_hexdigit) == 4 => 6,
        Some(b'a' | b'b' | b'e' | b'E' | b'f' | b'n' | b'r' | b't' | b'v' | b'\\') => 2,
        _ => 0,
    }
}

// --- merge ---------------------------------------------------------------

/// all commands of the three files
struct Files<'a> {
    atuin: Vec<Entry<'a>>,
    runs: Vec<Run>,
    full: Vec<Entry<'a>>,
    zsh: Vec<Entry<'a>>,
}

struct Command<'a> {
    ts: i64,
    text: &'a str,
    from: &'static str,
    /// ts is borrowed from a neighbour
    approx: bool,
    run: Option<&'a Run>,
}

/// how far apart two stores can date the same run of a command
const TWIN_MS: i64 = 5_000;
const NONE: u32 = u32::MAX;

/// all commands in order of time, and the hosts that are this machine
fn merge<'a>(f: &'a Files) -> (Vec<Command<'a>>, Vec<&'a str>) {
    // commands with the same key get the same number, so that all else is a lookup by index
    let mut ids: IdMap<u32> = IdMap::with_capacity_and_hasher(f.zsh.len() + f.atuin.len(), Default::default());
    let mut number = |entries: &[Entry]| -> Vec<usize> {
        entries
            .iter()
            .map(|e| {
                let next = ids.len() as u32;
                *ids.entry(e.key).or_insert(next) as usize
            })
            .collect()
    };
    let (zsh, atuin, full) = (number(&f.zsh), number(&f.atuin), number(&f.full));
    let mut verbatim: Vec<Option<&str>> = vec![None; ids.len()];
    for (c, &id) in f.zsh.iter().zip(&zsh).chain(f.atuin.iter().zip(&atuin)) {
        verbatim[id] = Some(&c.text);
    }
    // the runs of each command, a list in order of time
    let (mut first, mut next) = (vec![NONE; ids.len()], vec![NONE; atuin.len()]);
    for (i, &id) in atuin.iter().enumerate().rev() {
        next[i] = std::mem::replace(&mut first[id], i as u32);
    }

    // how often a command ran, and when for the first time
    let mut dated: Vec<(u32, i64)> = vec![(0, 0); ids.len()];
    let mut date = |id: usize, ts: i64| {
        let d = &mut dated[id];
        *d = if d.0 == 0 { (1, ts) } else { (d.0 + 1, d.1) };
    };
    let mut cmds: Vec<Command> = Vec::with_capacity(f.atuin.len() + f.full.len());
    for ((c, run), &id) in f.atuin.iter().zip(&f.runs).zip(&atuin) {
        date(id, c.ts);
        cmds.push(Command { ts: c.ts, text: &c.text, from: "atuin", approx: false, run: Some(run) });
    }
    // the same run in both: atuin knows more. its host is then this machine
    let mut local: Vec<&str> = Vec::new();
    let since = f.atuin.first().map_or(i64::MAX, |c| c.ts - TWIN_MS);
    for (c, &id) in f.full.iter().zip(&full) {
        let (mut before, mut i) = (NONE, if c.ts >= since { first[id] } else { NONE });
        while i != NONE && (f.atuin[i as usize].ts - c.ts).abs() > TWIN_MS {
            (before, i) = (i, next[i as usize]);
        }
        if i == NONE {
            date(id, c.ts);
            cmds.push(Command { ts: c.ts, text: verbatim[id].unwrap_or(&c.text), from: "fullhistory", approx: false, run: None });
            continue;
        }
        *(if before == NONE { &mut first[id] } else { &mut next[before as usize] }) = next[i as usize];
        let host = f.runs[i as usize].host.as_str();
        if !local.contains(&host) {
            local.push(host);
        }
    }

    let mut in_zsh = vec![0u32; ids.len()];
    zsh.iter().for_each(|&id| in_zsh[id] += 1);
    // .zsh_history is in order, so a command that ran exactly once dates the ones after it
    let anchor = |id: usize| if dated[id].0 == 1 && in_zsh[id] == 1 { dated[id].1 } else { 0 };
    let mut last = zsh.iter().map(|&id| anchor(id)).find(|t| *t != 0).unwrap_or(0);
    for (c, &id) in f.zsh.iter().zip(&zsh) {
        if dated[id].0 > 0 {
            last = last.max(anchor(id));
        } else if c.ts != 0 || last != 0 {
            cmds.push(Command { ts: if c.ts != 0 { c.ts } else { last }, text: &c.text, from: "zsh_history", approx: c.ts == 0, run: None });
        }
    }
    cmds.sort_by_key(|c| c.ts);
    (cmds, local)
}

// --- days ----------------------------------------------------------------

struct Row<'a> {
    cmd: &'a Command<'a>,
    /// the command without its credentials
    text: &'a str,
}

/// 1.2s, 3m
fn fmt_ms(ms: i64) -> String {
    if ms >= 60_000 {
        return format!("{}m", (ms as f64 / 60_000.0 + 0.5).floor());
    }
    // toFixed(1) rounds an exact half up, format! to even
    if ms.rem_euclid(500) == 250 {
        let tenths = (ms + 50).div_euclid(100);
        return format!("{}.{}s", tenths / 10, tenths % 10);
    }
    format!("{:.1}s", ms as f64 / 1000.0)
}

impl Row<'_> {
    fn write(&self, local: &[&str], out: &mut String) {
        out.push_str("$ ");
        out.push_str(self.text);
        if let Some(r) = self.cmd.run {
            out.push_str("\n[");
            if !local.contains(&r.host.as_str()) {
                out.push_str(&r.host);
                out.push(':');
            }
            out.push_str(&r.cwd);
            out.push_str("] ");
            out.push_str(&if r.exit == -1 { "no exit code".into() } else { format!("exit {}, {}", r.exit, fmt_ms(r.ms)) });
        } else if self.cmd.approx {
            out.push_str("\n[time approximate]");
        }
    }

    fn content(&self, local: &[&str]) -> String {
        let mut out = String::with_capacity(self.text.len() + 64);
        self.write(local, &mut out);
        out
    }
}

/// the commands of each day, without what looks like a password typed at the wrong prompt
fn days<'a>(cmds: &'a [Command], clean: &'a [&Clean], programs: &HashSet<String>) -> Vec<(String, Vec<Row<'a>>)> {
    // a first word is a program if it worked once, or was used in two ways that look like a command
    let (mut known, mut uses): (IdMap<()>, IdMap<&str>) = Default::default();
    for (c, t) in cmds.iter().zip(clean) {
        if c.run.is_some_and(|r| r.exit == 0) || t.syntax && *uses.entry(t.word).or_insert(t.text()) != t.text() {
            known.insert(t.word, ());
        }
    }
    let mut days: Vec<(String, Vec<Row>)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut slot = (i64::MIN, 0);
    for (c, t) in cmds.iter().zip(clean) {
        if t.is_stray(|w| known.contains_key(&w)) && !programs.contains(t.command_word()) {
            continue;
        }
        // the local date changes at a quarter of an hour at the earliest
        if c.ts.div_euclid(900_000) != slot.0 {
            let day = fmt_date(c.ts as f64)[..10].replace('/', "-");
            let i = *at.entry(day.clone()).or_insert_with(|| {
                days.push((day, Vec::new()));
                days.len() - 1
            });
            slot = (c.ts.div_euclid(900_000), i);
        }
        days[slot.1].1.push(Row { cmd: c, text: t.text() });
    }
    days
}

// --- index ---------------------------------------------------------------

pub fn sync(w: &mut Writer, o: &Opts, now: &Now, meta: &mut Metas, cache: &mut Cache) -> Res<usize> {
    let changed = changed(now, meta);
    let Some(enabled) = meta.get(ENABLED).filter(|_| !changed.is_empty()) else { return Ok(0) };
    let programs = js::parse(enabled.as_bytes()).into_iter().flat_map(js::Raw::items).filter_map(|p| Some(p.str()?.into_owned())).collect();
    for (key, stamp) in &changed {
        meta.set(w.db, key, stamp)?;
    }
    let text = |path: &str| std::fs::read(path).unwrap_or_default();
    let (full, zsh, atuin) = std::thread::scope(|s| {
        let full = s.spawn(|| js::into_string(text(&o.full_history)));
        let zsh = s.spawn(|| unmetafy(text(&o.zsh_history)));
        let atuin = read_atuin(&o.atuin_db);
        (full.join().unwrap(), zsh.join().unwrap(), atuin)
    });
    let atuin = match atuin {
        Ok(a) => a,
        Err(e) => {
            // a locked or changed atuin db must not keep the transcripts from being indexed
            for key in meta.under(FILE).map(|(k, _)| format!("{FILE}{k}")).collect::<Vec<_>>() {
                meta.remove(w.db, &key)?;
            }
            eprintln!("[tardigrade] shell history skipped: {e}");
            return Ok(0);
        }
    };
    let files = std::thread::scope(|s| {
        let (full, zsh) = (s.spawn(|| full_history(&full)), s.spawn(|| zsh_history(&zsh)));
        let (mut entries, mut runs) = (Vec::with_capacity(atuin.len()), Vec::with_capacity(atuin.len()));
        for (ts, text, run) in atuin {
            if let Some(e) = typed([(ts, Cow::Owned(text))].into_iter()).pop() {
                entries.push(e);
                runs.push(run);
            }
        }
        Files { atuin: entries, runs, full: full.join().unwrap(), zsh: zsh.join().unwrap() }
    });
    let (cmds, local) = merge(&files);
    let clean = cache.redacted.update(cmds.iter().map(|c| c.text));
    let days = days(&cmds, &clean, &programs);

    let hashes = par_map(4, &days, |(_, rows)| {
        let mut all = String::with_capacity(rows.len() * 80);
        for (i, r) in rows.iter().enumerate() {
            if i > 0 {
                all.push('\0');
            }
            all.push_str(&r.cmd.ts.to_string());
            all.push(' ');
            r.write(&local, &mut all);
        }
        bun_hash(all.as_bytes())
    });
    let mut gone: HashSet<String> = meta.under(DAY).map(|(d, _)| d.to_owned()).collect();
    let mut sessions = 0;
    for ((day, rows), hash) in days.iter().zip(hashes) {
        gone.remove(day);
        let key = format!("{DAY}{day}");
        if meta.get(&key) == Some(&hash) {
            continue;
        }
        let id = format!("{SHELL}:{day}");
        w.drop_session(&id)?;
        // every cwd of the day, so the directory filter finds it
        let mut dirs: Vec<&str> = Vec::new();
        for d in rows.iter().filter_map(|r| Some(r.cmd.run?.cwd.as_str())).filter(|d| !d.is_empty()) {
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }
        let (ts, updated_ts) = (rows[0].cmd.ts as f64, rows[rows.len() - 1].cmd.ts as f64);
        let mut s =
            w.session(Meta { id: &id, source: SHELL, ts, updated_ts, title: Some(format!("zsh {day}")), directory: dirs.join(":"), agent: None, parent: None })?;
        s.set_preview(&format!("{} commands", rows.len()));
        for r in rows {
            let content = r.content(&local);
            s.add(Turn { pos: 0, msg_id: r.cmd.from.into(), ts: r.cmd.ts as f64, role: "user", kind: "shell", tool: None, call_id: None, content, model: None });
        }
        sessions += usize::from(s.save(w)?);
        meta.set(w.db, &key, &hash)?;
    }
    for day in gone {
        w.drop_session(&format!("{SHELL}:{day}"))?;
        meta.remove(w.db, &format!("{DAY}{day}"))?;
    }
    Ok(sessions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_ignore_what_echo_expands() {
        let key = |s: &str| {
            let mut out = String::new();
            key(s, &mut out);
            out
        };
        assert_eq!(key("printf 'a\\nb'"), key("printf 'a\nb'"));
        assert_eq!(key("a \\n b"), "anb"); // the run of blanks takes the backslash along
        assert_eq!(key("\\x1b[0m \\033 \\u00e9x\\q é\u{a0}ї"), "[0m033u00e9xqéї");
        assert_eq!((fmt_ms(250), fmt_ms(3200), fmt_ms(59_999), fmt_ms(90_000)), ("0.3s".into(), "3.2s".into(), "60.0s".into(), "2m".into()));
    }

    #[test]
    fn full_history_entries_start_at_their_header() {
        let all = "junk\n12 2026-12-05T21:45:00+0100 ls -la\n13 2026-12-05T21:45:01+0100 printf 'a\nb'14 2026-12-05T21:45:02+0100 pwd\n15 2026-13-05T21:45:02+0100 bad\n16 2026-12-05T21:45:03+0100  hidden\n";
        let got: Vec<(i64, String)> = full_history(all).into_iter().map(|e| (e.ts, e.text.into_owned())).collect();
        assert_eq!(got, [(1_796_503_500_000, "ls -la".into()), (1_796_503_501_000, "printf 'a\nb'".into()), (1_796_503_502_000, "pwd".into())]);
    }
}
