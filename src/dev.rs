//! For the scripts in compare/, which hold this version against the TypeScript one.

use crate::js::{self, Obj, Raw};
use crate::sources::redact;
use crate::tools::Reader;
use std::io::{BufRead, Read, Write};
use std::time::Instant;

/// tool calls from stdin, one `{"tool", "input", "session"}` per line, run on the index as it is. Prints
/// `{"ms", "out"}` for each: the best time of three and the answer
pub fn replay(index: &str) -> Result<(), String> {
    let mut reader = Reader::open(index).map_err(|e| e.to_string())?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for line in std::io::stdin().lock().split(b'\n') {
        let line = line.map_err(|e| e.to_string())?;
        let Some([tool, Some(input), session]) = js::parse_fields(&line, ["tool", "input", "session"]) else { continue };
        let (tool, session) = (tool.and_then(Raw::str).unwrap_or_default(), session.and_then(Raw::str));
        let (mut best, mut answer) = (f64::MAX, Ok(Vec::new()));
        for _ in 0..3 {
            let start = Instant::now();
            answer = reader.call(&tool, input, session.as_deref());
            best = best.min(start.elapsed().as_secs_f64() * 1e3);
        }
        let mut line = Vec::new();
        let mut o = Obj::new(&mut line);
        o.num("ms", best);
        match answer {
            Ok(json) => o.str("out", &String::from_utf8_lossy(&json)),
            Err(e) => o.str("error", &e.0),
        }
        o.end();
        line.push(b'\n');
        out.write_all(&line).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// commands from stdin, each ended by a NUL, back without their credentials
pub fn redact() -> Result<(), String> {
    let mut all = Vec::new();
    std::io::stdin().read_to_end(&mut all).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(all.len());
    for cmd in js::into_string(all).split_terminator('\0') {
        out.extend_from_slice(redact::redact(cmd, &mut |_, _| {}).as_bytes());
        out.push(0);
    }
    std::io::stdout().write_all(&out).map_err(|e| e.to_string())
}
