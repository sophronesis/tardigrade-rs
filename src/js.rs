//! The JavaScript behaviour that decides what lands in the index and what a tool prints: JSON.parse and
//! JSON.stringify on borrowed bytes, UTF-16 lengths, `\s`, number formatting. The TypeScript version wrote
//! the index this program shares, so a turn has to come out the same here, byte for byte.

use memchr::memchr;
use std::borrow::Cow;

/// one JSON value out of a text that was checked, without the whitespace around it
#[derive(Clone, Copy)]
pub struct Raw<'a>(&'a [u8]);

/// JSON.parse: None where it would throw
pub fn parse(src: &[u8]) -> Option<Raw<'_>> {
    let mut s = Scan { b: src, i: 0 };
    s.space();
    let at = s.i;
    s.value(0)?;
    let end = s.i;
    s.space();
    (s.i == src.len()).then(|| Raw(&src[at..end]))
}

/// `parse` for a text that has to be an object, picking out fields in the same pass
pub fn parse_fields<'a, const N: usize>(src: &'a [u8], keys: [&str; N]) -> Option<[Option<Raw<'a>>; N]> {
    let mut s = Scan { b: src, i: 0 };
    s.space();
    if s.peek() != Some(b'{') {
        return None;
    }
    let mut out = [None; N];
    s.object(0, |k, v| pick(&keys, &mut out, k, v))?;
    s.space();
    (s.i == src.len()).then_some(out)
}

fn pick<'a, const N: usize>(keys: &[&str; N], out: &mut [Option<Raw<'a>>; N], key: &'a [u8], value: Raw<'a>) {
    let hit = if memchr(b'\\', key).is_none() {
        keys.iter().position(|k| k.as_bytes() == key)
    } else {
        let k = unescape(key);
        keys.iter().position(|x| *x == k)
    };
    // a key that comes twice: the last one wins, as in JSON.parse
    if let Some(i) = hit {
        out[i] = Some(value);
    }
}

impl<'a> Raw<'a> {
    fn first(self) -> u8 {
        self.0[0]
    }

    pub fn is_string(self) -> bool {
        self.first() == b'"'
    }

    pub fn is_object(self) -> bool {
        self.first() == b'{'
    }

    pub fn is_array(self) -> bool {
        self.first() == b'['
    }

    pub fn is_null(self) -> bool {
        self.first() == b'n'
    }

    pub fn is_true(self) -> bool {
        self.first() == b't'
    }

    /// what `if (value)` makes of it
    pub fn truthy(self) -> bool {
        match self.first() {
            b'n' | b'f' => false,
            b'"' => self.0.len() > 2,
            b'{' | b'[' | b't' => true,
            _ => self.num().is_some_and(|n| n != 0.0),
        }
    }

    pub fn num(self) -> Option<f64> {
        matches!(self.first(), b'-' | b'0'..=b'9').then(|| std::str::from_utf8(self.0).ok()?.parse().ok()).flatten()
    }

    /// the text of a string, None for anything else
    pub fn str(self) -> Option<Cow<'a, str>> {
        self.is_string().then(|| unescape(&self.0[1..self.0.len() - 1]))
    }

    pub fn fields<const N: usize>(self, keys: [&str; N]) -> [Option<Raw<'a>>; N] {
        let mut out = [None; N];
        if self.is_object() {
            Scan { b: self.0, i: 0 }.object(0, |k, v| pick(&keys, &mut out, k, v));
        }
        out
    }

    pub fn get(self, key: &str) -> Option<Raw<'a>> {
        self.fields([key])[0]
    }

    /// the string under a key
    pub fn text(self, key: &str) -> Option<Cow<'a, str>> {
        self.get(key)?.str()
    }

    /// key and value of an object, in the order of the text
    pub fn entries(self) -> Vec<(Cow<'a, str>, Raw<'a>)> {
        let mut out = Vec::new();
        if self.is_object() {
            Scan { b: self.0, i: 0 }.object(0, |k, v| out.push((unescape(k), v)));
        }
        out
    }

    /// the elements of an array, nothing for any other value
    pub fn items(self) -> Items<'a> {
        let mut s = Scan { b: self.0, i: 1 };
        if self.is_array() {
            s.space();
        } else {
            s.i = self.0.len();
        }
        Items { s }
    }

    /// JSON.stringify(JSON.parse(text))
    pub fn stringify(self, out: &mut Vec<u8>) {
        match self.first() {
            b'"' => requote(&self.0[1..self.0.len() - 1], out),
            b'[' => {
                out.push(b'[');
                for (i, v) in self.items().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    v.stringify(out);
                }
                out.push(b']');
            }
            b'{' => {
                let mut entries = self.entries();
                order_keys(&mut entries);
                out.push(b'{');
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    quote(k, out);
                    out.push(b':');
                    v.stringify(out);
                }
                out.push(b'}');
            }
            b'-' | b'0'..=b'9' => {
                // a short plain integer is its own shortest form
                if self.0.len() <= 15 && self.0.iter().all(u8::is_ascii_digit) {
                    out.extend_from_slice(self.0);
                } else {
                    number(self.num().unwrap_or(f64::NAN), out);
                }
            }
            _ => out.extend_from_slice(self.0),
        }
    }

    pub fn to_json(self) -> String {
        let mut out = Vec::with_capacity(self.0.len());
        self.stringify(&mut out);
        into_string(out)
    }
}

pub struct Items<'a> {
    s: Scan<'a>,
}

impl<'a> Iterator for Items<'a> {
    type Item = Raw<'a>;

    fn next(&mut self) -> Option<Raw<'a>> {
        let s = &mut self.s;
        if matches!(s.peek(), None | Some(b']')) {
            return None;
        }
        let at = s.i;
        s.value(0)?;
        let v = Raw(&s.b[at..s.i]);
        s.space();
        if s.peek() == Some(b',') {
            s.i += 1;
            s.space();
        }
        Some(v)
    }
}

/// the order Object.keys gives: array indexes first, ascending; a key that came twice keeps its first place and last value
pub fn order_keys<V: Copy>(entries: &mut Vec<(Cow<'_, str>, V)>) {
    if entries.len() < 2 {
        return;
    }
    let mut seen = std::collections::HashMap::with_capacity(entries.len());
    let mut twice = false;
    for (i, (k, v)) in entries.iter().enumerate() {
        seen.entry(k.to_string())
            .and_modify(|e: &mut (usize, V)| {
                e.1 = *v;
                twice = true
            })
            .or_insert((i, *v));
    }
    if twice {
        let mut i = 0;
        entries.retain_mut(|(k, v)| {
            let (first, last) = seen[k.as_ref()];
            let keep = first == i;
            *v = last;
            i += 1;
            keep
        });
    }
    if entries.iter().any(|(k, _)| array_index(k).is_some()) {
        entries.sort_by_key(|(k, _)| array_index(k).map_or(u64::MAX, u64::from));
    }
}

fn array_index(k: &str) -> Option<u32> {
    let ok = k == "0" || (matches!(k.as_bytes(), [b'1'..=b'9', rest @ ..] if rest.iter().all(u8::is_ascii_digit)) && k.len() <= 10);
    if !ok {
        return None;
    }
    k.parse().ok().filter(|n| *n != u32::MAX)
}

// --- scanner -------------------------------------------------------------

struct Scan<'a> {
    b: &'a [u8],
    i: usize,
}

const MAX_DEPTH: u32 = 2_000;

impl<'a> Scan<'a> {
    #[inline]
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    #[inline]
    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.i += 1;
        }
    }

    fn value(&mut self, depth: u32) -> Option<()> {
        match self.peek()? {
            b'"' => self.string(),
            b'{' => self.object(depth, |_, _| ()),
            b'[' => {
                if depth > MAX_DEPTH {
                    return None;
                }
                self.i += 1;
                self.space();
                if self.peek()? == b']' {
                    self.i += 1;
                    return Some(());
                }
                loop {
                    self.space();
                    self.value(depth + 1)?;
                    self.space();
                    self.i += 1;
                    match self.b[self.i - 1..].first()? {
                        b',' => {}
                        b']' => return Some(()),
                        _ => return None,
                    }
                }
            }
            b't' => self.word(b"true"),
            b'f' => self.word(b"false"),
            b'n' => self.word(b"null"),
            _ => self.numeral(),
        }
    }

    fn object(&mut self, depth: u32, mut each: impl FnMut(&'a [u8], Raw<'a>)) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.i += 1;
        self.space();
        if self.peek()? == b'}' {
            self.i += 1;
            return Some(());
        }
        loop {
            self.space();
            if self.peek()? != b'"' {
                return None;
            }
            let at = self.i;
            self.string()?;
            let key = &self.b[at + 1..self.i - 1];
            self.space();
            if self.peek()? != b':' {
                return None;
            }
            self.i += 1;
            self.space();
            let at = self.i;
            self.value(depth + 1)?;
            each(key, Raw(&self.b[at..self.i]));
            self.space();
            let next = self.peek()?;
            self.i += 1;
            match next {
                b',' => {}
                b'}' => return Some(()),
                _ => return None,
            }
        }
    }

    fn string(&mut self) -> Option<()> {
        self.i += 1;
        loop {
            self.i += plain_len(&self.b[self.i..]);
            match self.peek()? {
                b'"' => {
                    self.i += 1;
                    return Some(());
                }
                b'\\' => match self.b.get(self.i + 1)? {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => self.i += 2,
                    b'u' => {
                        hex4(self.b.get(self.i + 2..self.i + 6)?)?;
                        self.i += 6;
                    }
                    _ => return None,
                },
                _ => return None,
            }
        }
    }

    fn word(&mut self, w: &[u8]) -> Option<()> {
        self.b[self.i..].starts_with(w).then(|| self.i += w.len())
    }

    fn numeral(&mut self) -> Option<()> {
        if self.peek()? == b'-' {
            self.i += 1;
        }
        if self.peek()? == b'0' {
            self.i += 1;
        } else {
            self.digits()?;
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            self.digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            self.digits()?;
        }
        Some(())
    }

    fn digits(&mut self) -> Option<()> {
        let at = self.i;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        (self.i > at).then_some(())
    }
}

/// bytes up to the next quote, backslash or control character
#[cfg(target_arch = "x86_64")]
#[inline]
fn plain_len(b: &[u8]) -> usize {
    use std::arch::x86_64::*;
    let mut i = 0;
    // SAFETY: SSE2 is part of x86_64, every load stays inside `b`
    unsafe {
        let (quote, back, ctl) = (_mm_set1_epi8(b'"' as i8), _mm_set1_epi8(b'\\' as i8), _mm_set1_epi8(0x1f));
        while i + 16 <= b.len() {
            let v = _mm_loadu_si128(b.as_ptr().add(i).cast());
            let stop = _mm_or_si128(_mm_cmpeq_epi8(v, quote), _mm_cmpeq_epi8(v, back));
            let stop = _mm_or_si128(stop, _mm_cmpeq_epi8(_mm_min_epu8(v, ctl), v));
            let m = _mm_movemask_epi8(stop) as u32;
            if m != 0 {
                return i + m.trailing_zeros() as usize;
            }
            i += 16;
        }
    }
    i + b[i..].iter().take_while(|c| !matches!(c, b'"' | b'\\' | 0..=0x1f)).count()
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn plain_len(b: &[u8]) -> usize {
    b.iter().take_while(|c| !matches!(c, b'"' | b'\\' | 0..=0x1f)).count()
}

fn hex4(b: &[u8]) -> Option<u16> {
    let mut n = 0u16;
    for c in b {
        n = n << 4 | (*c as char).to_digit(16)? as u16;
    }
    Some(n)
}

// --- strings -------------------------------------------------------------

enum Unit {
    Char(char),
    /// half of a surrogate pair on its own
    Lone(u16),
}

/// the escape at the start of `b` (which begins with the backslash) and its length
fn escape(b: &[u8]) -> (Unit, usize) {
    let c = match b[1] {
        b'b' => '\u{8}',
        b'f' => '\u{c}',
        b'n' => '\n',
        b'r' => '\r',
        b't' => '\t',
        b'u' => {
            let hi = hex4(&b[2..6]).unwrap_or(0xfffd);
            if !(0xd800..0xe000).contains(&hi) {
                return (Unit::Char(char::from_u32(hi.into()).unwrap_or('\u{fffd}')), 6);
            }
            if hi < 0xdc00
                && b.len() >= 12
                && b[6..8] == *b"\\u"
                && let Some(lo @ 0xdc00..0xe000) = hex4(&b[8..12])
            {
                let c = 0x10000 + ((u32::from(hi) - 0xd800) << 10) + (u32::from(lo) - 0xdc00);
                return (Unit::Char(char::from_u32(c).unwrap_or('\u{fffd}')), 12);
            }
            return (Unit::Lone(hi), 6);
        }
        c => c as char,
    };
    (Unit::Char(c), 2)
}

/// the inside of a JSON string as text; half a surrogate pair becomes U+FFFD, as it does on its way into SQLite
fn unescape(b: &[u8]) -> Cow<'_, str> {
    let Some(first) = memchr(b'\\', b) else { return String::from_utf8_lossy(b) };
    let mut out = Vec::with_capacity(b.len());
    let (mut at, mut next) = (0, Some(first));
    while let Some(i) = next {
        out.extend_from_slice(&b[at..i]);
        let (unit, len) = escape(&b[i..]);
        match unit {
            Unit::Char(c) if c.is_ascii() => out.push(c as u8),
            Unit::Char(c) => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            Unit::Lone(_) => out.extend_from_slice("\u{fffd}".as_bytes()),
        }
        at = i + len;
        next = memchr(b'\\', &b[at..]).map(|n| at + n);
    }
    out.extend_from_slice(&b[at..]);
    Cow::Owned(into_string(out))
}

pub fn into_string(b: Vec<u8>) -> String {
    String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// the inside of a JSON string, written again the way JSON.stringify would
fn requote(b: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    let mut at = 0;
    while let Some(i) = memchr(b'\\', &b[at..]).map(|n| at + n) {
        put_text(&b[at..i], out);
        let (unit, len) = escape(&b[i..]);
        match unit {
            Unit::Char(c) => quote_char(c, out),
            Unit::Lone(u) => lone(u, out),
        }
        at = i + len;
    }
    put_text(&b[at..], out);
    out.push(b'"');
}

fn put_text(b: &[u8], out: &mut Vec<u8>) {
    match std::str::from_utf8(b) {
        Ok(_) => out.extend_from_slice(b),
        Err(_) => out.extend_from_slice(String::from_utf8_lossy(b).as_bytes()),
    }
}

fn lone(u: u16, out: &mut Vec<u8>) {
    out.extend_from_slice(format!("\\u{u:04x}").as_bytes());
}

fn quote_char(c: char, out: &mut Vec<u8>) {
    match c {
        '"' => out.extend_from_slice(b"\\\""),
        '\\' => out.extend_from_slice(b"\\\\"),
        '\u{8}' => out.extend_from_slice(b"\\b"),
        '\u{c}' => out.extend_from_slice(b"\\f"),
        '\n' => out.extend_from_slice(b"\\n"),
        '\r' => out.extend_from_slice(b"\\r"),
        '\t' => out.extend_from_slice(b"\\t"),
        c if c < ' ' => lone(c as u16, out),
        c => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
    }
}

fn quote_body(s: &str, out: &mut Vec<u8>) {
    let b = s.as_bytes();
    let mut at = 0;
    loop {
        let n = plain_len(&b[at..]);
        out.extend_from_slice(&b[at..at + n]);
        at += n;
        let Some(c) = b.get(at) else { return };
        quote_char(*c as char, out);
        at += 1;
    }
}

/// JSON.stringify of a string
pub fn quote(s: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    quote_body(s, out);
    out.push(b'"');
}

/// `text.slice(0, max)`: JavaScript counts UTF-16 units, and a cut through a pair leaves its first half
pub struct Clip<'a> {
    pub text: &'a str,
    half: Option<u16>,
    /// length in UTF-16 units
    pub len: usize,
    pub cut: bool,
}

pub fn clip(s: &str, max: usize) -> Clip<'_> {
    if s.len() <= max {
        return Clip { text: s, half: None, len: len16(s), cut: false };
    }
    let mut units = 0;
    for (i, c) in s.char_indices() {
        if units == max {
            return Clip { text: &s[..i], half: None, len: max, cut: true };
        }
        if units + c.len_utf16() > max {
            return Clip { text: &s[..i], half: Some(c.encode_utf16(&mut [0; 2])[0]), len: max, cut: true };
        }
        units += c.len_utf16();
    }
    Clip { text: s, half: None, len: units, cut: false }
}

impl Clip<'_> {
    pub fn quote(&self, out: &mut Vec<u8>) {
        out.push(b'"');
        quote_body(self.text, out);
        if let Some(u) = self.half {
            lone(u, out);
        }
        out.push(b'"');
    }

    /// as it ends up in SQLite
    pub fn stored(&self) -> String {
        if self.half.is_some() { format!("{}\u{fffd}", self.text) } else { self.text.to_owned() }
    }
}

pub fn len16(s: &str) -> usize {
    s.bytes().map(|b| usize::from(b & 0xc0 != 0x80) + usize::from(b >= 0xf0)).sum()
}

/// what `\s` matches and trim() removes
pub fn is_space(c: char) -> bool {
    matches!(c, '\t'..='\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

pub fn trim(s: &str) -> &str {
    s.trim_matches(is_space)
}

pub fn blank(s: &str) -> bool {
    s.chars().all(is_space)
}

/// `text.replace(/\s+/g, " ").slice(0, 160)`
pub fn preview(s: &str) -> String {
    let mut out = String::with_capacity(160);
    let (mut units, mut space) = (0, false);
    for c in s.chars() {
        let c = if is_space(c) { ' ' } else { c };
        if c == ' ' && space {
            continue;
        }
        space = c == ' ';
        if units + c.len_utf16() > 160 {
            if units < 160 {
                out.push('\u{fffd}');
            }
            break;
        }
        out.push(c);
        units += c.len_utf16();
    }
    out
}

// --- numbers -------------------------------------------------------------

/// a number the way JSON.stringify prints it
pub fn number(n: f64, out: &mut Vec<u8>) {
    if !n.is_finite() {
        return out.extend_from_slice(b"null");
    }
    if n == 0.0 {
        return out.push(b'0');
    }
    if n.abs() < 1e15 && n.fract() == 0.0 {
        return out.extend_from_slice((n as i64).to_string().as_bytes());
    }
    // shortest digits that read back as n, then Number::toString's rules for where the point goes
    let e = format!("{:e}", n.abs());
    let (digits, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let digits: String = digits.chars().filter(char::is_ascii_digit).collect();
    let (k, point) = (digits.len() as i32, exp.parse::<i32>().unwrap_or(0) + 1);
    let mut s = String::from(if n < 0.0 { "-" } else { "" });
    if k <= point && point <= 21 {
        s += &digits;
        s.extend(std::iter::repeat_n('0', (point - k) as usize));
    } else if 0 < point && point <= 21 {
        s += &digits[..point as usize];
        s.push('.');
        s += &digits[point as usize..];
    } else if -6 < point && point <= 0 {
        s += "0.";
        s.extend(std::iter::repeat_n('0', -point as usize));
        s += &digits;
    } else {
        s += &digits[..1];
        if k > 1 {
            s.push('.');
            s += &digits[1..];
        }
        s += if point > 0 { "e+" } else { "e-" };
        s += &(point - 1).abs().to_string();
    }
    out.extend_from_slice(s.as_bytes());
}

// --- output --------------------------------------------------------------

/// writes one JSON object field by field
pub struct Obj<'a> {
    pub out: &'a mut Vec<u8>,
    first: bool,
}

impl<'a> Obj<'a> {
    pub fn new(out: &'a mut Vec<u8>) -> Self {
        out.push(b'{');
        Obj { out, first: true }
    }

    pub fn key(&mut self, k: &str) -> &mut Vec<u8> {
        if !std::mem::take(&mut self.first) {
            self.out.push(b',');
        }
        quote(k, self.out);
        self.out.push(b':');
        self.out
    }

    pub fn str(&mut self, k: &str, v: &str) {
        quote(v, self.key(k));
    }

    pub fn opt(&mut self, k: &str, v: Option<&str>) {
        let out = self.key(k);
        match v {
            Some(v) => quote(v, out),
            None => out.extend_from_slice(b"null"),
        }
    }

    pub fn int(&mut self, k: &str, v: i64) {
        number(v as f64, self.key(k));
    }

    pub fn num(&mut self, k: &str, v: f64) {
        number(v, self.key(k));
    }

    pub fn bool(&mut self, k: &str, v: bool) {
        self.key(k).extend_from_slice(if v { b"true" } else { b"false" });
    }

    pub fn end(self) {
        self.out.push(b'}');
    }
}

/// JSON.stringify(value, null, 2)
pub fn pretty(raw: Raw<'_>, indent: usize, out: &mut Vec<u8>) {
    let pad = |out: &mut Vec<u8>, n: usize| {
        out.push(b'\n');
        out.extend(std::iter::repeat_n(b' ', n * 2));
    };
    let entries: Vec<(Option<Cow<str>>, Raw)> = if raw.is_object() {
        raw.entries().into_iter().map(|(k, v)| (Some(k), v)).collect()
    } else if raw.is_array() {
        raw.items().map(|v| (None, v)).collect()
    } else {
        return raw.stringify(out);
    };
    let (open, close) = if raw.is_object() { (b'{', b'}') } else { (b'[', b']') };
    out.push(open);
    for (i, (k, v)) in entries.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        pad(out, indent + 1);
        if let Some(k) = k {
            quote(k, out);
            out.extend_from_slice(b": ");
        }
        pretty(*v, indent + 1, out);
    }
    if !entries.is_empty() {
        pad(out, indent);
    }
    out.push(close);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(s: &str) -> Option<String> {
        parse(s.as_bytes()).map(Raw::to_json)
    }

    #[test]
    fn json_round_trip_is_javascripts() {
        for (src, want) in [
            (r#" { "b" : 1.0 , "a" : [ 1e3, -0, 0.1, 1E21, 1.5e-7, 12345678901234567890 ] } "#, r#"{"b":1,"a":[1000,0,0.1,1e+21,1.5e-7,12345678901234567000]}"#),
            (r#""\u00e9\/\u001F\u0041\ud83c\udf89\ud83c x""#, "\"é/\\u001fA🎉\\ud83c x\""),
            (r#"{"x":1,"2":2,"x":3,"10":0,"1":5,"01":6}"#, r#"{"1":5,"2":2,"10":0,"x":3,"01":6}"#),
            ("[]", "[]"),
            ("{}", "{}"),
            ("[[],[1,[2]],{\"a\":{}}]", "[[],[1,[2]],{\"a\":{}}]"),
        ] {
            assert_eq!(round(src).as_deref(), Some(want), "{src}");
        }
        for bad in ["", "{", "{\"a\":}", "[1,]", "[1 2]", "{\"a\":1,}", "01", "1.", "\"a", "\"\\x\"", "\"a\nb\"", "nul", "{} x", "{'a':1}"] {
            assert!(round(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn numbers_print_like_javascript() {
        for (n, want) in [
            (-14.14, "-14.14"),
            (-9.0, "-9"),
            (1e21, "1e+21"),
            (1.5e-7, "1.5e-7"),
            (1e-6, "0.000001"),
            (123456789012345680000.0, "123456789012345680000"),
            (0.1 + 0.2, "0.30000000000000004"),
            (5e-324, "5e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (-0.0, "0"),
            (f64::NAN, "null"),
            (9007199254740993.0, "9007199254740992"),
        ] {
            let mut out = Vec::new();
            number(n, &mut out);
            assert_eq!(String::from_utf8(out).unwrap(), want);
        }
    }

    #[test]
    fn clips_by_utf16_units() {
        let show = |s: &str, n| {
            let c = clip(s, n);
            let mut o = Vec::new();
            c.quote(&mut o);
            (into_string(o), c.len, c.cut)
        };
        assert_eq!(show("ab🎉c", 3), ("\"ab\\ud83c\"".into(), 3, true));
        assert_eq!(show("ab🎉c", 4), ("\"ab🎉\"".into(), 4, true));
        assert_eq!(show("ab🎉c", 5), ("\"ab🎉c\"".into(), 5, false));
        assert_eq!(show("фй", 2), ("\"фй\"".into(), 2, false));
        assert_eq!(preview(&format!("  a \n\t b{}", "🎉".repeat(100))), format!(" a b{}", "🎉".repeat(78)));
        assert_eq!(preview(&format!("abc{}", "🎉".repeat(100))), format!("abc{}\u{fffd}", "🎉".repeat(78)));
    }
}
