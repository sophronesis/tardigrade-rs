//! Local time, ISO timestamps, wyhash, paths.

use std::path::Path;

/// local time as YYYY/MM/DD HH:MM, prefix-comparable
pub fn fmt_date(ms: f64) -> String {
    let secs = (ms.trunc() as i64).div_euclid(1000) as libc::time_t;
    // SAFETY: tm is plain data and localtime_r only writes into it
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    format!("{}/{:02}/{:02} {:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

/// Date.parse for the ISO 8601 forms the logs use; milliseconds, further digits are cut off
pub fn parse_iso(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let num = |at: usize, len: usize| -> Option<i64> {
        let d = b.get(at..at + len)?;
        d.iter().all(u8::is_ascii_digit).then(|| d.iter().fold(0, |n, c| n * 10 + i64::from(c - b'0')))
    };
    let is = |at: usize, c: u8| b.get(at) == Some(&c);
    let (year, month, day) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    if !is(4, b'-') || !is(7, b'-') || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if b.len() == 10 {
        return Some((days * 86_400_000) as f64);
    }
    if !is(10, b'T') && !is(10, b' ') || !is(13, b':') {
        return None;
    }
    let (hour, minute) = (num(11, 2)?, num(14, 2)?);
    let (mut at, mut sec, mut ms) = (16, 0, 0);
    if is(16, b':') {
        sec = num(17, 2)?;
        at = 19;
        if is(19, b'.') {
            let len = b[20..].iter().take_while(|c| c.is_ascii_digit()).count();
            if len == 0 {
                return None;
            }
            ms = (0..3).fold(0, |n, i| n * 10 + if i < len { i64::from(b[20 + i] - b'0') } else { 0 });
            at = 20 + len;
        }
    }
    if hour > 24 || minute > 59 || sec > 59 {
        return None;
    }
    let local = ((days * 24 + hour) * 60 + minute) * 60 + sec;
    let secs = match b.get(at) {
        Some(b'Z') if b.len() == at + 1 => local,
        Some(sign @ (b'+' | b'-')) => {
            let m = if is(at + 3, b':') { at + 4 } else { at + 3 };
            let off = num(at + 1, 2)? * 3600 + num(m, 2)? * 60;
            if b.len() != m + 2 {
                return None;
            }
            if *sign == b'+' { local - off } else { local + off }
        }
        // no zone: local time
        // SAFETY: tm is plain data, mktime reads and normalizes it
        None => unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            tm.tm_year = year as i32 - 1900;
            tm.tm_mon = month as i32 - 1;
            tm.tm_mday = day as i32;
            tm.tm_hour = hour as i32;
            tm.tm_min = minute as i32;
            tm.tm_sec = sec as i32;
            tm.tm_isdst = -1;
            libc::mktime(&mut tm) as i64
        },
        _ => return None,
    };
    Some((secs * 1000 + ms) as f64)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

pub fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64)
}

/// a file time as JavaScript has it (stat.mtimeMs): milliseconds with a fraction
pub fn time_ms(t: std::io::Result<std::time::SystemTime>) -> f64 {
    t.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs() as f64 * 1000.0 + f64::from(d.subsec_nanos()) / 1e6)
}

/// size and mtime of a file as the index keeps them, to see whether it changed
pub fn stamp(size: u64, mtime: f64) -> String {
    format!("{size}:{}", (mtime + 0.5).floor())
}

pub fn stamp_of(path: &str) -> Option<String> {
    let m = std::fs::metadata(path).ok()?;
    Some(stamp(m.len(), time_ms(m.modified())))
}

pub fn join(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches('/'))
}

pub fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

/// `Bun.hash(text).toString(16)`
pub fn bun_hash(input: &[u8]) -> String {
    format!("{:x}", hash64(input))
}

/// a map by `hash64` of something: the hash is the key, and is not hashed again
pub type IdMap<V> = std::collections::HashMap<u64, V, std::hash::BuildHasherDefault<Id>>;

#[derive(Default)]
pub struct Id(u64);

impl std::hash::Hasher for Id {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, _: &[u8]) {
        unreachable!("only u64 keys")
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

/// wyhash with seed 0, as in Zig's standard library
pub fn hash64(input: &[u8]) -> u64 {
    const S: [u64; 4] = [0xa076_1d64_78bd_642f, 0xe703_7ed1_a0b4_28db, 0x8ebc_6af0_9c88_c6e3, 0x5899_65cc_7537_4cc3];
    let mul = |a: u64, b: u64| {
        let x = u128::from(a) * u128::from(b);
        (x as u64, (x >> 64) as u64)
    };
    let mix = |a: u64, b: u64| {
        let (lo, hi) = mul(a, b);
        lo ^ hi
    };
    let r8 = |at: usize| u64::from_le_bytes(input[at..at + 8].try_into().unwrap());
    let r4 = |at: usize| u64::from(u32::from_le_bytes(input[at..at + 4].try_into().unwrap()));
    let len = input.len();
    let mut seed = mix(S[0], S[1]);
    let (a, b);
    if len <= 16 {
        if len >= 4 {
            let (end, quarter) = (len - 4, (len >> 3) << 2);
            a = r4(0) << 32 | r4(quarter);
            b = r4(end) << 32 | r4(end - quarter);
        } else if len > 0 {
            a = u64::from(input[0]) << 16 | u64::from(input[len >> 1]) << 8 | u64::from(input[len - 1]);
            b = 0;
        } else {
            (a, b) = (0, 0);
        }
    } else {
        let mut at = 0;
        if len >= 48 {
            let mut lanes = [seed; 3];
            while at + 48 < len {
                for (i, lane) in lanes.iter_mut().enumerate() {
                    *lane = mix(r8(at + 16 * i) ^ S[i + 1], r8(at + 16 * i + 8) ^ *lane);
                }
                at += 48;
            }
            seed = lanes[0] ^ lanes[1] ^ lanes[2];
        }
        while at + 16 < len {
            seed = mix(r8(at) ^ S[1], r8(at + 8) ^ seed);
            at += 16;
        }
        a = r8(len - 16);
        b = r8(len - 8);
    }
    let (a, b) = mul(a ^ S[1], b ^ seed);
    mix(a ^ S[0] ^ len as u64, b ^ S[1])
}

/// run `f` over the items on a few threads, results in the order of the items
pub fn par_map<T: Sync, R: Send>(threads: usize, items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    if threads < 2 || items.len() < 2 {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let work = || {
        let mut out = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(x) = items.get(i) else { return out };
            out.push((i, f(x)));
        }
    };
    let mut all: Vec<(usize, R)> = std::thread::scope(|s| {
        let rest: Vec<_> = (1..threads.min(items.len())).map(|_| s.spawn(work)).collect();
        let mut all = work();
        all.extend(rest.into_iter().flat_map(|h| h.join().unwrap()));
        all
    });
    all.sort_unstable_by_key(|(i, _)| *i);
    all.into_iter().map(|(_, r)| r).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_dates_parse_like_javascript() {
        for (s, want) in [
            ("2026-12-05T21:45:00.123987Z", Some(1_796_507_100_123.0)),
            ("2026-12-05T21:45:00.1Z", Some(1_796_507_100_100.0)),
            ("2026-12-05T21:45:00+02:00", Some(1_796_499_900_000.0)),
            ("2026-12-05T21:45:00+0200", Some(1_796_499_900_000.0)),
            ("2026-12-05", Some(1_796_428_800_000.0)),
            ("2024-02-29T00:00Z", Some(1_709_164_800_000.0)),
            ("nope", None),
            ("2026-13-05", None),
            ("2026-12-05T21:45:00.Z", None),
        ] {
            assert_eq!(parse_iso(s), want, "{s}");
        }
    }

    #[test]
    fn hash_is_buns() {
        // made with Bun.hash(text).toString(16)
        let text: Vec<u8> = (0..200).map(|i| 32 + (i * 37 % 95) as u8).collect();
        for (len, want) in [
            (0, "409638ee2bde459"),
            (1, "dd8c1d71c68adfa4"),
            (3, "56950295eff0527e"),
            (4, "fcc2ac664d670121"),
            (8, "d225ae7a49fdd218"),
            (16, "6ac428ea27f0ca67"),
            (17, "2d08573d0984e8fe"),
            (32, "68c6acfc2b409824"),
            (47, "1c4196657407d5bc"),
            (48, "f1127b0eb08631af"),
            (49, "f2792219169132f0"),
            (95, "9e8f876c624dfa9b"),
            (96, "ff802fca8610d465"),
            (97, "58e3d07edf972360"),
            (144, "12253d5d3097dfcb"),
            (200, "fe8a35dd0fe1c02"),
        ] {
            assert_eq!(bun_hash(&text[..len]), want, "{len} bytes");
        }
        assert_eq!(bun_hash("привіт світ".as_bytes()), "f9355e5e23cce06a");
        assert_eq!(bun_hash(&[b'x'; 5000]), "3f21fd25c2b1fa01");
    }
}
