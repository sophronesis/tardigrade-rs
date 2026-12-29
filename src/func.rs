//! Two SQL functions for queries that look at every turn, which is what most `sessions_query` calls do:
//! `LIKE` with a vectorized substring search, and `tardigrade_shown(id)`, false for turns that are left out.

use rusqlite::{Connection, ffi};
use std::cell::UnsafeCell;
use std::ffi::{c_int, c_void};
use std::sync::Arc;

// --- turns to leave out --------------------------------------------------

/// one bit per turn id; owned by a reader, read by its connection's `tardigrade_shown`
#[derive(Default)]
pub struct Hidden(UnsafeCell<Vec<u64>>);

// SAFETY: only the reader holding the connection touches it, and a reader is used by one thread at a time
unsafe impl Send for Hidden {}
unsafe impl Sync for Hidden {}

impl Hidden {
    /// call between statements: the SQL function reads this while one runs
    pub fn replace(&self, ids: impl Iterator<Item = i64>) {
        // SAFETY: see above, no statement is running and nobody else holds a reference
        let bits = unsafe { &mut *self.0.get() };
        bits.clear();
        for id in ids.filter(|id| *id >= 0) {
            let word = (id >> 6) as usize;
            if word >= bits.len() {
                bits.resize(word + 1, 0);
            }
            bits[word] |= 1 << (id & 63);
        }
    }

    fn has(&self, id: i64) -> bool {
        // SAFETY: only changed between statements
        let bits = unsafe { &*self.0.get() };
        usize::try_from(id >> 6).ok().and_then(|w| bits.get(w)).is_some_and(|w| w >> (id & 63) & 1 == 1)
    }
}

unsafe extern "C" fn shown(ctx: *mut ffi::sqlite3_context, _: c_int, args: *mut *mut ffi::sqlite3_value) {
    // SAFETY: SQLite calls this with one argument and the pointer given at registration
    unsafe {
        let hidden = &*ffi::sqlite3_user_data(ctx).cast::<Hidden>();
        ffi::sqlite3_result_int(ctx, c_int::from(!hidden.has(ffi::sqlite3_value_int64(*args))));
    }
}

unsafe extern "C" fn drop_hidden(p: *mut c_void) {
    // SAFETY: the Arc::into_raw of `register`
    drop(unsafe { Arc::from_raw(p.cast::<Hidden>()) });
}

// --- LIKE ----------------------------------------------------------------

/// how common a byte is in the logs, roughly; the search looks for the rarest ones of the needle
fn common(b: u8) -> u32 {
    match b {
        b' ' => 150,
        b'e' => 85,
        b't' => 65,
        b'a' | b's' | b'o' | b'i' | b'n' => 55,
        b'r' => 50,
        b'c' | b'l' | b'd' => 35,
        b'p' | b'u' | b'm' | b'h' | b'"' | b'\\' | b'/' => 25,
        b'f' | b'g' | b'\n' | b'.' | b'-' | b'0'..=b'9' => 15,
        b'b' | b'y' | b'w' | b'v' | b'k' | b'_' | b',' | b':' | b'=' => 12,
        0x80..=0xbf | 0xd0 | 0xd1 => 20,
        _ => 5,
    }
}

/// a text to find, ASCII letters in either case
struct Needle {
    low: Vec<u8>,
    /// where its two rarest bytes are
    at: [usize; 2],
}

impl Needle {
    fn new(text: &[u8]) -> Needle {
        let low = text.to_ascii_lowercase();
        let mut order: Vec<usize> = (0..low.len()).collect();
        order.sort_by_key(|&i| common(low[i]));
        let first = order.first().copied().unwrap_or(0);
        // the same byte twice tells less than two different ones
        let second = order.iter().copied().find(|&i| low[i] != low[first]).or_else(|| order.get(1).copied()).unwrap_or(first);
        Needle { low, at: [first, second] }
    }

    fn is_at(&self, hay: &[u8], i: usize) -> bool {
        hay.get(i..i + self.low.len()).is_some_and(|h| h.eq_ignore_ascii_case(&self.low))
    }

    fn find(&self, hay: &[u8], from: usize) -> Option<usize> {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: checked right above
            return unsafe { self.find_avx2(hay, from) };
        }
        self.find_any(hay, from)
    }

    fn find_any(&self, hay: &[u8], mut from: usize) -> Option<usize> {
        let at = self.at[0];
        let rare = *self.low.get(at)?;
        loop {
            let i = from + memchr::memchr2(rare, rare.to_ascii_uppercase(), hay.get(from + at..)?)?;
            if self.is_at(hay, i) {
                return Some(i);
            }
            from = i + 1;
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn find_avx2(&self, hay: &[u8], mut from: usize) -> Option<usize> {
        use std::arch::x86_64::*;
        let [a, b] = self.at;
        let (x, y) = (*self.low.get(a)?, self.low[b]);
        // a letter with bit 0x20 set is its lower case
        let case = |c: u8| _mm256_set1_epi8(if c.is_ascii_lowercase() { 0x20 } else { 0 });
        let (cx, cy, x, y) = (case(x), case(y), _mm256_set1_epi8(x as i8), _mm256_set1_epi8(y as i8));
        let far = a.max(b);
        let hit = |i: usize| {
            // SAFETY: the callers check that i + far + 32 is inside
            let (p, q) = unsafe { (_mm256_loadu_si256(hay.as_ptr().add(i + a).cast()), _mm256_loadu_si256(hay.as_ptr().add(i + b).cast())) };
            _mm256_and_si256(_mm256_cmpeq_epi8(_mm256_or_si256(p, cx), x), _mm256_cmpeq_epi8(_mm256_or_si256(q, cy), y))
        };
        while from + far + 128 <= hay.len() {
            let h = [hit(from), hit(from + 32), hit(from + 64), hit(from + 96)];
            let any = _mm256_or_si256(_mm256_or_si256(h[0], h[1]), _mm256_or_si256(h[2], h[3]));
            if _mm256_testz_si256(any, any) == 0 {
                for (k, h) in h.into_iter().enumerate() {
                    let mut bits = _mm256_movemask_epi8(h) as u32;
                    while bits != 0 {
                        let i = from + 32 * k + bits.trailing_zeros() as usize;
                        if self.is_at(hay, i) {
                            return Some(i);
                        }
                        bits &= bits - 1;
                    }
                }
            }
            from += 128;
        }
        while from + far + 32 <= hay.len() {
            let mut bits = _mm256_movemask_epi8(hit(from)) as u32;
            while bits != 0 {
                let i = from + bits.trailing_zeros() as usize;
                if self.is_at(hay, i) {
                    return Some(i);
                }
                bits &= bits - 1;
            }
            from += 32;
        }
        self.find_any(hay, from)
    }
}

/// the pattern between two '%': texts with exactly one character ('_') between them
struct Piece {
    texts: Vec<Vec<u8>>,
    /// index of the longest text, which is what gets searched for
    best: usize,
    needle: Needle,
}

impl Piece {
    fn new(p: &[u8]) -> Piece {
        let texts: Vec<Vec<u8>> = p.split(|b| *b == b'_').map(<[u8]>::to_vec).collect();
        let best = (0..texts.len()).max_by_key(|&i| (texts[i].len(), std::cmp::Reverse(i))).unwrap_or(0);
        Piece { needle: Needle::new(&texts[best]), best, texts }
    }

    fn is_empty(&self) -> bool {
        self.texts.len() == 1 && self.texts[0].is_empty()
    }

    /// texts[from..], each behind one character, starting at `i`: where they end
    fn after(&self, s: &[u8], mut i: usize, from: usize) -> Option<usize> {
        for t in &self.texts[from..] {
            i += 1 + s.get(i + 1..)?.iter().take_while(|b| **b & 0xc0 == 0x80).count();
            if i > s.len() || !s.get(i..i + t.len())?.eq_ignore_ascii_case(t) {
                return None;
            }
            i += t.len();
        }
        Some(i)
    }

    /// texts[..to] in front of `i`, each followed by one character: where they start
    fn before(&self, s: &[u8], mut i: usize, to: usize, floor: usize) -> Option<usize> {
        for t in self.texts[..to].iter().rev() {
            i = (floor..i).rev().find(|&j| s[j] & 0xc0 != 0x80)?;
            let start = i.checked_sub(t.len()).filter(|&j| j >= floor)?;
            if !s[start..i].eq_ignore_ascii_case(t) {
                return None;
            }
            i = start;
        }
        Some(i)
    }

    fn matches_at(&self, s: &[u8], i: usize) -> Option<usize> {
        let first = &self.texts[0];
        s.get(i..i + first.len())?.eq_ignore_ascii_case(first).then(|| self.after(s, i + first.len(), 1))?
    }

    fn matches_end(&self, s: &[u8], floor: usize) -> bool {
        let last = &self.texts[self.texts.len() - 1];
        s.len().checked_sub(last.len()).is_some_and(|i| i >= floor && s[i..].eq_ignore_ascii_case(last) && self.before(s, i, self.texts.len() - 1, floor).is_some())
    }

    /// the end of the first match from `from` on
    fn find(&self, s: &[u8], from: usize) -> Option<usize> {
        if self.needle.low.is_empty() {
            return self.after(s, from, 1);
        }
        let mut at = from;
        loop {
            let i = self.needle.find(s, at)?;
            if self.before(s, i, self.best, from).is_some()
                && let Some(end) = self.after(s, i + self.needle.low.len(), self.best + 1)
            {
                return Some(end);
            }
            at = i + 1;
        }
    }
}

/// `text LIKE pattern` as SQLite does it: '%' any run, '_' one character, ASCII letters in either case, and a text
/// ends at its first NUL
pub struct Pattern {
    head: Piece,
    middle: Vec<Piece>,
    /// None: there is no '%'
    tail: Option<Piece>,
}

impl Pattern {
    pub fn new(p: &[u8]) -> Pattern {
        let p = &p[..memchr::memchr(0, p).unwrap_or(p.len())];
        let mut pieces: Vec<Piece> = p.split(|b| *b == b'%').map(Piece::new).collect();
        let tail = if pieces.len() > 1 { pieces.pop() } else { None };
        let head = pieces.remove(0);
        pieces.retain(|p| !p.is_empty());
        Pattern { head, middle: pieces, tail }
    }

    pub fn matches(&self, s: &[u8]) -> bool {
        let open_end = self.tail.as_ref().is_some_and(Piece::is_empty);
        // looking for a NUL reads the whole text, which finding something in it may not have to
        let s = if open_end { s } else { &s[..memchr::memchr(0, s).unwrap_or(s.len())] };
        let end = self.head.matches_at(s, 0).and_then(|start| self.middle.iter().try_fold(start, |at, p| p.find(s, at)));
        let Some(end) = end else { return false };
        match &self.tail {
            None => end == s.len(),
            // every piece matched as early as possible: a NUL in front of the end is in front of any other match too
            Some(_) if open_end => memchr::memchr(0, &s[..end]).is_none(),
            Some(tail) => tail.matches_end(s, end),
        }
    }
}

/// the text of a value; None for NULL
unsafe fn text<'a>(v: *mut ffi::sqlite3_value) -> Option<&'a [u8]> {
    // SAFETY: a protected value of the running call; its text stays valid until the call returns
    unsafe {
        let p = ffi::sqlite3_value_text(v);
        (!p.is_null()).then(|| std::slice::from_raw_parts(p, ffi::sqlite3_value_bytes(v) as usize))
    }
}

unsafe extern "C" fn drop_pattern(p: *mut c_void) {
    // SAFETY: the Box::into_raw of `like`
    drop(unsafe { Box::from_raw(p.cast::<Pattern>()) });
}

unsafe extern "C" fn like(ctx: *mut ffi::sqlite3_context, _: c_int, args: *mut *mut ffi::sqlite3_value) {
    // SAFETY: SQLite calls this with two arguments: like(pattern, text). The auxiliary data of argument 0 is only ever
    // set to a Pattern, and only kept while that argument is a constant
    unsafe {
        let Some(s) = text(*args.add(1)) else { return ffi::sqlite3_result_null(ctx) };
        let known = ffi::sqlite3_get_auxdata(ctx, 0).cast::<Pattern>();
        if let Some(p) = known.as_ref() {
            return ffi::sqlite3_result_int(ctx, c_int::from(p.matches(s)));
        }
        let Some(p) = text(*args) else { return ffi::sqlite3_result_null(ctx) };
        let p = Box::new(Pattern::new(p));
        ffi::sqlite3_result_int(ctx, c_int::from(p.matches(s)));
        // SQLite may drop it right away
        ffi::sqlite3_set_auxdata(ctx, 0, Box::into_raw(p).cast(), Some(drop_pattern));
    }
}

pub fn register(db: &Connection, hidden: &Arc<Hidden>) -> rusqlite::Result<()> {
    // SAFETY: the connection is open, both functions take the number of arguments they are registered with, and the
    // reference handed over with `shown` is released by its destructor (which SQLite also calls on failure)
    unsafe {
        let user = Arc::into_raw(Arc::clone(hidden)).cast_mut().cast::<c_void>();
        let plain = ffi::SQLITE_UTF8 | ffi::SQLITE_INNOCUOUS;
        let made = [
            ffi::sqlite3_create_function_v2(db.handle(), c"tardigrade_shown".as_ptr(), 1, plain, user, Some(shown), None, None, Some(drop_hidden)),
            ffi::sqlite3_create_function_v2(db.handle(), c"like".as_ptr(), 2, plain | ffi::SQLITE_DETERMINISTIC, std::ptr::null_mut(), Some(like), None, None, None),
        ];
        match made.into_iter().find(|rc| *rc != ffi::SQLITE_OK) {
            Some(rc) => Err(rusqlite::Error::SqliteFailure(ffi::Error::new(rc), None)),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// every pattern over a few characters on every short text, against SQLite's own LIKE
    #[test]
    fn like_is_sqlites() {
        let db = Connection::open_in_memory().unwrap();
        let mut q = db.prepare("SELECT ?1 LIKE ?2").unwrap();
        let words = |alphabet: &[&str], max: usize| {
            let mut all = vec![String::new()];
            let mut from = 0;
            for _ in 0..max {
                let to = all.len();
                for i in from..to {
                    all.extend(alphabet.iter().map(|a| format!("{}{a}", all[i])).collect::<Vec<_>>());
                }
                from = to;
            }
            all
        };
        let texts = words(&["a", "B", "é", "\0"], 5);
        for p in words(&["A", "b", "é", "%", "_"], 4) {
            let like = Pattern::new(p.as_bytes());
            for t in &texts {
                let want: bool = q.query_row([t, &p], |r| r.get(0)).unwrap();
                assert_eq!(like.matches(t.as_bytes()), want, "{t:?} LIKE {p:?}");
            }
        }
    }

    #[test]
    fn long_texts_too() {
        let db = Connection::open_in_memory().unwrap();
        let mut q = db.prepare("SELECT ?1 LIKE ?2").unwrap();
        for pad in [0, 1, 30, 31, 32, 33, 95, 96, 97, 127, 128, 129, 300] {
            for tail in [0, 1, 31, 32, 33, 128, 200] {
                let text = format!("{}flake.NIX_x{}", "fla é".repeat(pad), " nix".repeat(tail));
                for p in ["%flake.nix%", "%FLAKE_nix_X%", "%nix_x%", "%flake.nix", "%x% nix", "%nixos%", "fla%flake.nix%nix", "%e%.%_x%"] {
                    let want: bool = q.query_row([text.as_str(), p], |r| r.get(0)).unwrap();
                    assert_eq!(Pattern::new(p.as_bytes()).matches(text.as_bytes()), want, "{pad} {tail} {p}");
                }
            }
        }
    }
}
