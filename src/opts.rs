//! Paths and switches from the environment, the same variables as the TypeScript version (src/env.ts).

use crate::util::join;
use std::env::{var, var_os};

pub struct Opts {
    pub index_db: String,
    pub source_db: String,
    /// live Claude Code transcripts
    pub claude_dir: String,
    /// older transcripts in the same <project>/<session>.jsonl layout, source "archive"
    pub archive_dirs: Vec<String>,
    /// ~/.claude/history.jsonl: prompts of sessions with no transcript anywhere
    pub claude_history: String,
    /// unpacked claude.ai exports, one subdir per export
    pub web_dirs: Vec<String>,
    pub claude_memory: bool,
    pub web_memory: bool,
    pub atuin_db: String,
    pub full_history: String,
    pub zsh_history: String,
    /// opencode agents whose sessions are skipped (memory-plugin forks), by prefix
    pub exclude_agents: Vec<String>,
}

pub fn home() -> String {
    var("HOME").unwrap_or_default()
}

pub fn claude_home() -> String {
    var("CLAUDE_CONFIG_DIR").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| join(&home(), ".claude"))
}

impl Opts {
    pub fn from_env() -> Opts {
        let data = var("XDG_DATA_HOME").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| join(&home(), ".local/share"));
        let own = |name: &str| join(&data, &format!("opencode-tardigrade/{name}"));
        let or = |key: &str, default: String| var(key).unwrap_or(default);
        let dirs = |v: String| v.split(':').filter(|d| !d.is_empty()).map(str::to_owned).collect();
        let on = |key: &str| var_os(key).is_none_or(|v| v != "0");
        Opts {
            source_db: or("TARDIGRADE_SOURCE_DB", join(&data, "opencode/opencode.db")),
            index_db: or("TARDIGRADE_INDEX_DB", own("index.sqlite")),
            claude_dir: or("TARDIGRADE_CLAUDE_DIR", join(&claude_home(), "projects")),
            archive_dirs: dirs(or("TARDIGRADE_ARCHIVE_DIRS", own("archive/claude-projects"))),
            claude_history: or("TARDIGRADE_CLAUDE_HISTORY", join(&claude_home(), "history.jsonl")),
            web_dirs: dirs(or("TARDIGRADE_WEB_DIRS", own("web"))),
            claude_memory: on("TARDIGRADE_CLAUDE_MEMORY"),
            web_memory: on("TARDIGRADE_WEB_MEMORY"),
            atuin_db: or("TARDIGRADE_ATUIN_DB", join(&data, "atuin/history.db")),
            full_history: or("TARDIGRADE_FULL_HISTORY", join(&home(), "zsh/.fullhistory")),
            zsh_history: or("TARDIGRADE_ZSH_HISTORY", join(&home(), ".zsh_history")),
            exclude_agents: vec!["opencode-memory-".into()],
        }
    }
}
