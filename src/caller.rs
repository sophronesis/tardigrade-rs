//! Which session is calling. Its own turns that are still in the model's context (everything from its last compaction
//! on) are left out of the answers: the agent has them already, and they would be the best hits for whatever it is
//! working on.
//!
//! - Claude Code (MCP server, or the CLI in its Bash tool): the nearest claude process above this one. Claude Code
//!   keeps ~/.claude/sessions/<pid>.json with the process's current sessionId
//! - the CLI in opencode's shell tool: OPENCODE_SESSION_ID, when an opencode process is the nearer of the two
//! - no /proc: OPENCODE_SESSION_ID, then CLAUDE_CODE_SESSION_ID
//!
//! TARDIGRADE_SESSION_ID overrides all of it, set to the empty string it turns the filter off.

use crate::js::{self, Raw};
use crate::opts::claude_home;
use crate::util::join;

#[derive(Debug, Default, PartialEq)]
pub struct Caller {
    /// the calling session's id as the index has it; None = nothing to leave out
    pub session: Option<String>,
    /// how it was found, for the CLI's note
    pub via: String,
}

struct Proc {
    parent: u32,
    /// start time in clock ticks, what Claude Code calls procStart
    start: String,
    comm: String,
}

fn proc(root: &str, pid: u32) -> Option<Proc> {
    let stat = String::from_utf8_lossy(&std::fs::read(format!("{root}/{pid}/stat")).ok()?).into_owned();
    // "pid (comm) state ppid ...": comm may hold spaces and parens, the fields behind it don't
    let (head, fields) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = fields.split_ascii_whitespace().collect();
    Some(Proc { parent: fields.get(1)?.parse().ok()?, start: fields.get(19).copied().unwrap_or_default().to_owned(), comm: head.split_once('(')?.1.to_owned() })
}

/// the session a live Claude Code process is in, from the file it keeps
fn claude_session(dir: &str, pid: u32, start: &str) -> Option<String> {
    let raw = std::fs::read(format!("{dir}/{pid}.json")).ok()?;
    let [its_pid, session, started] = js::parse_fields(&raw, ["pid", "sessionId", "procStart"])?;
    let session = session.and_then(Raw::str).filter(|s| !s.is_empty())?;
    // the file can outlive its process: a pid that came back as another program must not match
    let started = started.filter(|s| !s.is_null()).map(|s| s.str().map_or_else(|| s.to_json(), |s| s.into_owned()));
    (its_pid?.num()? == f64::from(pid) && started.is_none_or(|s| s == start)).then(|| session.into_owned())
}

pub fn detect() -> Caller {
    find(|k| std::env::var(k).ok(), std::process::id(), "/proc", &join(&claude_home(), "sessions"))
}

fn find(env: impl Fn(&str) -> Option<String>, me: u32, proc_root: &str, sessions: &str) -> Caller {
    let some = |session: String, via: &str| Caller { session: Some(session).filter(|s| !s.is_empty()), via: via.to_owned() };
    if let Some(forced) = env("TARDIGRADE_SESSION_ID") {
        return some(forced, "TARDIGRADE_SESSION_ID");
    }
    let from_env = |key: &str| Some(some(env(key)?, key)).filter(|c| c.session.is_some());
    let none = |via: String| Caller { session: None, via };
    let mut pid = proc(proc_root, me).map_or(0, |p| p.parent);
    for _ in 0..64 {
        if pid <= 1 {
            break;
        }
        let Some(p) = proc(proc_root, pid) else { break };
        if let Some(s) = claude_session(sessions, pid, &p.start) {
            return some(s, &format!("claude pid {pid}"));
        }
        // a Claude Code without that file (older versions): the session it exported is the nearest one
        if p.comm == "claude" {
            return from_env("CLAUDE_CODE_SESSION_ID").unwrap_or_else(|| none(format!("claude pid {pid}")));
        }
        // opencode runs many sessions in one process: only its shell tool says which one. Without that (say an MCP
        // server opencode started) nothing further up applies either
        if p.comm.to_ascii_lowercase().contains("opencode") {
            return from_env("OPENCODE_SESSION_ID").unwrap_or_else(|| none(format!("opencode pid {pid}")));
        }
        pid = p.parent;
    }
    from_env("OPENCODE_SESSION_ID").or_else(|| from_env("CLAUDE_CODE_SESSION_ID")).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;

    #[test]
    fn the_nearest_agent_above_is_the_caller() {
        let dir = std::env::temp_dir().join(format!("tardigrade-caller-{}", std::process::id()));
        let (root, sessions) = (dir.join("proc"), dir.join("sessions"));
        let add = |pid: u32, comm: &str, parent: u32, start: u32| {
            fs::create_dir_all(root.join(pid.to_string())).unwrap();
            let rest = vec!["0"; 17].join(" ");
            fs::write(root.join(format!("{pid}/stat")), format!("{pid} ({comm}) S {parent} {rest} {start} 0 0\n")).unwrap();
        };
        fs::create_dir_all(&sessions).unwrap();
        add(10, "claude", 1, 100);
        add(11, "zsh (x) y", 10, 110);
        add(12, "tardigrade", 11, 120);
        add(20, ".opencode-wrapp", 10, 200);
        add(21, "tardigrade", 20, 210);
        add(30, "tardigrade", 1, 300);
        let record = |start: &str| fs::write(sessions.join("10.json"), format!(r#"{{"pid":10,"sessionId":"s-live","procStart":"{start}"}}"#)).unwrap();
        let run = |pid: u32, env: &[(&str, &str)]| {
            let env: HashMap<String, String> = env.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
            find(|k| env.get(k).cloned(), pid, root.to_str().unwrap(), sessions.to_str().unwrap()).session
        };
        let some = |s: &str| Some(s.to_owned());
        record("100");
        assert_eq!(run(12, &[]), some("s-live"));
        assert_eq!(run(12, &[("OPENCODE_SESSION_ID", "oc")]), some("s-live"));
        assert_eq!(run(21, &[("OPENCODE_SESSION_ID", "oc")]), some("oc"));
        assert_eq!(run(21, &[("CLAUDE_CODE_SESSION_ID", "cc")]), None);
        assert_eq!(run(30, &[("CLAUDE_CODE_SESSION_ID", "cc")]), some("cc"));
        assert_eq!(run(12, &[("TARDIGRADE_SESSION_ID", "")]), None);
        assert_eq!(run(12, &[("TARDIGRADE_SESSION_ID", "me")]), some("me"));
        // the pid came back as another program
        record("99");
        assert_eq!(run(12, &[]), None);
        assert_eq!(run(12, &[("CLAUDE_CODE_SESSION_ID", "cc")]), some("cc"));
        fs::remove_dir_all(dir).unwrap();
    }
}
