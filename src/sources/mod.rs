//! One module per log. Each copies what is past its watermark and leaves the log itself alone.

pub mod claude;
pub mod memory;
pub mod opencode;
pub mod redact;
pub mod shell;
pub mod web;

use crate::js::{Raw, blank};

/// text of a string or of an array of {type:"text", text} blocks; other blocks become [type]
pub fn text_of(content: Option<Raw>) -> String {
    let Some(c) = content else { return String::new() };
    if let Some(s) = c.str() {
        return s.into_owned();
    }
    let mut out = String::new();
    for b in c.items() {
        let [text, kind] = b.fields(["text", "type"]);
        let part = match (text.and_then(Raw::str), kind.and_then(Raw::str)) {
            (Some(t), _) => t.into_owned(),
            (None, Some(k)) => format!("[{k}]"),
            _ => continue,
        };
        if !part.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&part);
        }
    }
    out
}

/// JSON.stringify, "" for undefined
pub fn json(v: Option<Raw>) -> String {
    v.map(Raw::to_json).unwrap_or_default()
}

/// the output of a tool_result block
pub fn result_text(content: Option<Raw>, is_error: Option<Raw>) -> String {
    let mut out = match content.and_then(Raw::str) {
        Some(s) => s.into_owned(),
        None => text_of(content),
    };
    if out.is_empty() && !content.is_some_and(Raw::is_string) {
        out = json(content);
    }
    if is_error.is_some_and(Raw::truthy) { format!("error: {out}") } else { out }
}

/// the text under a key, unless there is nothing to see in it
pub fn visible(v: Option<Raw>) -> Option<String> {
    v.and_then(Raw::str).filter(|s| !blank(s)).map(|s| s.into_owned())
}
