//! Takes credentials out of shell commands before they are indexed: what is in the index an agent can read,
//! i.e. send to a model provider. Rather loses a harmless value than keeps a secret one. A port of the
//! TypeScript src/redact.ts that has to agree with it on every command (compare/redact.ts checks that):
//! both versions may mirror the same history into the same index. Rules, in order:
//!
//!   token       formats that identify themselves (ghp_..., AKIA..., JWT, PEM)
//!   named       a value whose name says secret: FOO_TOKEN=x, --password x, "apiKey": "x", X-Auth-Token: x
//!   positional  a secret by its place in a command: user:x@host, sshpass -p x, echo x | sudo -S
//!   random      long random-looking strings that are not a hash (git, nix, sha256)
//!   repeat      redact_all() only: a value found by one of the first three, in any other command
//!
//! The regex crate has no lookaround. A lookbehind in front becomes one consumed character that is not part of
//! group 1, a lookahead at the end becomes consumed text after the last group; `replace` puts both back.

use crate::js::{is_space, len16, trim};
use crate::util::{IdMap, hash64, par_map};
use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use regex::{Captures, Regex, RegexBuilder};
use std::borrow::Cow;
use std::sync::LazyLock;

pub const MARK: &str = "[redacted]";

/// told about every value taken out; `true` when it was found by more than its looks
type Hit<'a> = &'a mut dyn FnMut(bool, &str);

// --- patterns, written as JavaScript -------------------------------------

const SPACE: &str = r"\t\n\x0b\x0c\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}";

/// \w, \d and \b are ASCII in JavaScript, \s and `.` are its own sets
fn js(p: &str) -> Regex {
    let (mut out, mut class) = (String::new(), false);
    let mut chars = p.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let set = |s: &str| if class { s.to_owned() } else { format!("[{s}]") };
                out += &match chars.next() {
                    Some('w') => set("0-9A-Za-z_"),
                    Some('d') => set("0-9"),
                    Some('s') => set(SPACE),
                    Some('S') => format!("[^{SPACE}]"),
                    Some('b') => r"(?-u:\b)".to_owned(),
                    Some('/') => "/".to_owned(),
                    Some(e) => format!("\\{e}"),
                    None => String::new(),
                };
                continue;
            }
            '[' => class = true,
            ']' => class = false,
            '.' if !class => {
                out += r"[^\n\r\x{2028}\x{2029}]";
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    RegexBuilder::new(&out).size_limit(64 << 20).build().unwrap_or_else(|e| panic!("{p}: {e}"))
}

const UNIT: &str = r#""(?:[^"\\]|\\[\s\S])*"|'[^']*'|\\[\s\S]|[^\s"'\\&;|<>()]"#;
/// the same without a bare dash, for a word that must not start with one
const UNIT_NO_DASH: &str = r#""(?:[^"\\]|\\[\s\S])*"|'[^']*'|\\[\s\S]|[^\s"'\\&;|<>()-]"#;
const READS_SECRET: &str = r"sudo\s[^|\n]*?-\w*S\b|chpasswd|passwd|smbpasswd|cryptsetup|gpg2?\b|openssl|base64|age\b|agenix|sops|mkpasswd|(?:docker|podman|gh|wandb|cachix|vault)\s[^|\n]*?(?:login|auth)";

struct Rules {
    tokens: Regex,
    colon: Regex,
    assign: Regex,
    flag: Regex,
    positional: Vec<Regex>,
    only_flags: Regex,
    random: Regex,
    commits: Regex,
    hash_before: Regex,
    hash: Regex,
    camel: Regex,
    path: Regex,
    word: Regex,
    /// words a command must hold for `named` to change anything
    names: AhoCorasick,
    /// words that make a positional rule worth trying; the pattern's index leads to the rule in `tries`
    places: AhoCorasick,
    tries: Vec<usize>,
}

static R: LazyLock<Rules> = LazyLock::new(|| {
    // one shell word: quoted, or bare up to whitespace or an operator
    let word = format!("(?:{UNIT})+");
    let word_no_dash = format!("(?:{UNIT_NO_DASH})(?:{UNIT})*");
    let short = |tools: &str, flag: &str, glued: bool| format!(r"(\b(?:{tools})\b[^|;\n]*?\s-{flag}{})({word})", if glued { "" } else { r"\s*" });
    // (words one of which has to be there, pattern)
    let positional: Vec<(&[&str], String)> = vec![
        (&["://"], r#"((?i:[a-z])[\w+.-]{0,20}:\/\/[^\s/:@"']*:)([^\s/"']+)@"#.into()), // scheme://user:SECRET@host
        (&["://"], r"((?i:[a-z])[\w+.-]{0,20}:\/\/)([\w-]{16,})@".into()), // scheme://SECRET@host
        (&["ntfy.sh/"], r"(\bntfy\.sh\/)([\w-]+)".into()), // the topic is the password
        (&["WIFI:"], r#"(\bWIFI:[^"'\n]*?P:)((?:\\.|[^;\\])+)"#.into()), // wifi qr code
        (
            &["curl", "wget", "xh", "http", "aria2c", "yt-dlp"],
            // the flag stands after whitespace: right behind the first one, or further on
            format!(r#"(\b(?:curl|wget|xh|http|aria2c|yt-dlp)\s(?:[^|\n]*?[{}])??(?:-[uUa]|--user|--proxy-user|--auth)[=\s]*["']?[^\s:"'/]+:)([^\s"']+)"#, SPACE.replace(r"\n", "")),
        ),
        (&["sshpass", "yt-dlp", "mongo", "docker", "podman", "helm"], short(r"sshpass|yt-dlp|mongo|mongosh|(?:docker|podman|helm\s+registry)\s+login", "p", false)),
        (&["mysql", "mariadb", "7z", "rar"], short(r"mysql\w*|mariadb[\w-]*|7z[az]?|rar|unrar", "p", true)),
        (&["zip"], short("zip|unzip", "P", false)),
        (&["redis-cli"], short("redis-cli", "a", false)),
        (&["ldap"], short(r"ldap\w+", "w", false)),
        (&["ssh-keygen"], short("ssh-keygen", "[NP]", false)),
        (&["openssl"], short("openssl", "[kK]", false)),
        (&["openssl"], format!(r"(\bopenssl\s[^|\n]*?\bpass:)({word})")),
        (&["smbclient", "rpcclient", "net"], r#"(\b(?:smbclient|rpcclient|net)\s[^|\n]*?-U\s*["']?[^\s%"']+%)([^\s"']+)"#.into()),
        (
            &["nmcli", "iwctl", "wpa_cli", "aws", "npm"],
            format!(r#"((?i:\b(?:nmcli|iwctl|wpa_cli|aws|npm|pnpm)\s[^|;\n]*?(?:password|passphrase|psk|wep-key\d?|secret_access_key|session_token|_authToken))["']?\s+)({word_no_dash})"#),
        ),
        (&["adb"], r"(\badb\s+pair\s+\S+\s+)(\w+)".into()),
        (&["fastboot"], format!(r"(\bfastboot\s[^|;\n]*?\bunlock\s+)({word})")),
        (&["<<<"], format!(r"(\b(?:{READS_SECRET})[^|;\n]*?<<<\s*)({word})")),
        (&["echo", "print"], format!(r#"(\b(?:echo|printf|print)\s)((?:"(?:[^"\\]|\\[\s\S])*"|'[^']*'|\\[\s\S]|[^|\n"'\\])+)\|[^|\n]{{0,200}}?\b(?:{READS_SECRET})"#)),
        // everything after these is, or may hold, a credential
        (
            &[
                "atuin", "wandb", "vault", "cargo", "attic", "huggingface-cli", "hf", "bw", "cachix", "ngrok", "mullvad", "mkpasswd", "openssl", "htpasswd", "wpa_passphrase",
                "rclone", "oathtool", "dotool", "wtype",
            ],
            r"(\b(?:atuin\s+(?:login|register)|(?:wandb|vault|cargo|attic|huggingface-cli|hf\s+auth|bw)\s+login|bw\s+unlock|cachix\s+authtoken|ngrok\s+(?:config\s+add-)?authtoken|mullvad\s+account\s+(?:login|set)|mkpasswd|openssl\s+passwd|htpasswd|wpa_passphrase|rclone\s+obscure|oathtool|xdotool\s+type|ydotool\s+type|wtype)\s+)([^|;&\n]+)".into(),
        ),
    ];
    let (mut needles, mut tries) = (Vec::new(), Vec::new());
    for (i, (words, _)) in positional.iter().enumerate() {
        needles.extend(words.iter().copied());
        tries.extend(std::iter::repeat_n(i, words.len()));
    }
    let any_case = |words: &[&str]| AhoCorasickBuilder::new().ascii_case_insensitive(true).build(words).unwrap();
    Rules {
        tokens: js(&[
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z ]*PRIVATE KEY-----|$)",
            r"\bgh[pousr]_\w{20,}|\bgithub_pat_\w{20,}",
            r"\bgl(?:pat|dt|rt|cbt|ptt|ft|imt|agent|oas|soat)-[\w-]{16,}",
            r"\bsk-[\w-]{16,}", // openai, anthropic, openrouter, deepseek
            r"\b[rsp]k_(?:live|test)_\w{10,}|\bwhsec_\w{16,}",
            r"\bhf_[A-Za-z0-9]{20,}|\b(?:gsk_|xai-|pplx-|nvapi-|tgp_v1_)[\w-]{20,}",
            r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b",
            r"\bAIza[\w-]{30,}|\bya29\.[\w-]{10,}|\bGOCSPX-[\w-]{10,}",
            r"\bxox[a-z]-[\w-]{10,}|\bxapp-[\w-]{10,}|hooks\.slack\.com/services/[\w/]+|discord(?:app)?\.com/api/webhooks/[\w/-]+",
            r"(\b\d{8,10}:[\w-]{35})(?:[^\w-]|$)",     // telegram bot
            r"\beyJ[\w-]{8,}\.[\w-]{8,}(?:\.[\w-]*)?", // jwt
            r"\b(?:tskey|hskey)-[\w-]{10,}",
            r"\b(?:npm_|pypi-|do[opr]_v1_|glsa_|shpat_|lin_api_|ntn_|dckr_pat_)[\w-]{20,}",
            r"\bperm[:-][A-Za-z0-9+/=]{8,}\.[A-Za-z0-9+/=.]{8,}", // youtrack
            r"\bSG\.[\w-]{16,}\.[\w-]{16,}",
            r"\bAGE-SECRET-KEY-1[A-Z0-9]+",
            r"[\w.-]{1,64}:[A-Za-z0-9+/]{86}==", // nix signing key
            r"\b[xyz]prv[1-9A-HJ-NP-Za-km-z]{50,}",
            r#"otpauth://[^\s"']+"#,
        ]
        .join("|")),
        // names start at a word border and end somewhere, or a pasted blob takes quadratic time
        assign: js(&format!(r"(?:^|[^\w.])([A-Za-z_][\w.-]{{0,100}})(\s?=\s?)({word})")),
        flag: js(&format!(r"(?:^|[^\w-])(--?)([A-Za-z][\w-]*)(\s+)({word_no_dash})")),
        // json, yaml and http headers; an unquoted value runs to the closing quote or the end of the line
        colon: js(r#"(?:^|[^\w.])([A-Za-z_][\w.-]{0,100})(\\?["']?\s*:\s*)(\\?"(?:[^"\\]|\\[^"])*\\?"|'[^']*'|[^\s"'][^"'\n]*)"#),
        positional: positional.iter().map(|(_, p)| js(p)).collect(),
        only_flags: js(r"^(?:--?[\w-]+\s*)+$"),
        random: js(r"[A-Za-z0-9+/_-]{16,}={0,2}"),
        commits: js(r"\b(?:git|gh|nix|rev|commit|btih)"),
        // "sha256:<hex>", and "<name>-1:<base64>" = nix public key
        hash_before: js(r#"(?i:sha\d*|md5|digest|btih|-\d)["']?\s*[:=]\s*["']?$"#),
        hash: js(
            r"^(?:[0-9a-df-np-sv-z]{32}-|[0-9a-df-np-sv-z]{52}$|sha(?:1|256|384|512)-|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|AAAA[A-Z]3NzaC1|age1)",
        ),
        camel: js(r"^[a-z]*(?:[A-Z][a-z]+)+$"),
        path: js(r"^(?:~|\.{1,2})?\/[\w.@+-]+(?:\/|$)"),
        word: js(r"^(?i:true|false|yes|no|none|null|on|off|auto|default|basic|ask|-|\d{1,3})$"),
        names: any_case(&["token", "secret", "pass", "key", "mnemonic", "pwd", "pw", "psk", "cred", "cookie", "jwt", "totp", "authorization"]),
        places: any_case(&needles),
        tries,
    }
});

// --- machinery -----------------------------------------------------------

/// `text.replace(re, f)`: `behind` for a pattern that starts with one consumed character of context, `last` the
/// group the match really ends with. `f` returns None to leave a match as it is
fn replace<'t>(re: &Regex, text: &'t str, behind: bool, last: usize, mut f: impl FnMut(&Captures<'t>) -> Option<String>) -> Cow<'t, str> {
    let (mut out, mut copied, mut at) = (String::new(), 0, 0);
    while at <= text.len() {
        // the last character of the match before is context for this one
        let from = if behind { text[..at].char_indices().next_back().map_or(0, |(i, _)| i) } else { at };
        let Some(c) = re.captures_at(text, from) else { break };
        let (start, end) = (c.get(1).map_or(0, |m| m.start()), c.get(last).map_or(0, |m| m.end()));
        if let Some(new) = f(&c) {
            out.push_str(&text[copied..start]);
            out.push_str(&new);
            copied = end;
        }
        at = end;
    }
    if copied == 0 && out.is_empty() {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

/// `v.replace(/^\\?["']|\\?["']$/g, "")`
fn unquote(v: &str) -> &str {
    let q = |s: &str| s.starts_with(['"', '\'']);
    let v = if q(v) {
        &v[1..]
    } else if v.strip_prefix('\\').is_some_and(q) {
        &v[2..]
    } else {
        v
    };
    match v.strip_suffix(['"', '\'']) {
        Some(v) => v.strip_suffix('\\').unwrap_or(v),
        None => v,
    }
}

// --- named ---------------------------------------------------------------

/// FOO_TOKEN, apiKey, X-Auth-Token; not --password-file or --ask-sudo-password, which are about a secret
fn secret_name(name: &str) -> bool {
    if name == "PWD" || name == "OLDPWD" {
        return false;
    }
    let mut parts: Vec<String> = Vec::new();
    let mut prev = ' ';
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            let starts = !prev.is_ascii_alphanumeric() || c.is_ascii_uppercase() && (prev.is_ascii_lowercase() || prev.is_ascii_digit());
            if starts {
                parts.push(String::new());
            }
            if let Some(p) = parts.last_mut() {
                p.push(c.to_ascii_lowercase());
            }
        }
        prev = c;
    }
    let is = |p: Option<&String>, words: &[&str]| words.contains(&p.map_or("", String::as_str));
    if is(
        parts.last(),
        &[
            "file",
            "path",
            "dir",
            "stdin",
            "store",
            "env",
            "cmd",
            "command",
            "name",
            "id",
            "url",
            "type",
            "manager",
            "length",
            "authentication",
            "prompt",
            "ttl",
            "expiry",
            "limit",
            "count",
        ],
    ) || is(parts.first(), &["ask", "no", "use", "with", "show"])
    {
        return false;
    }
    parts.iter().enumerate().any(|(i, p)| {
        ["token", "secret", "password", "passwd", "passphrase", "passcode", "apikey", "authkey", "accesskey", "secretkey", "privatekey", "mnemonic"]
            .iter()
            .any(|s| p.ends_with(s))
            || ["pass", "pwd", "pw", "psk", "cred", "creds", "credential", "credentials", "cookie", "jwt", "totp", "authorization"].contains(&p.as_str())
            || p == "key"
                && i > 0
                && is(
                    parts.get(i - 1),
                    &["api", "auth", "access", "secret", "private", "priv", "encryption", "signing", "master", "account", "license", "preauth", "recovery", "unlock"],
                )
    })
}

/// false for $VAR, $(cmd), <placeholder>, paths, on/off words and small numbers
fn secret_value(quoted: &str) -> bool {
    let v = unquote(quoted);
    if v.is_empty() || v.contains(MARK) || v.starts_with(['$', '`', '<', '@']) || v.starts_with("{{") || R.word.is_match(v) {
        return false;
    }
    !R.path.is_match(v) || is_random(v)
}

/// the value of a secret name, "Bearer" and the like kept in front
fn value(v: &str, hit: Hit) -> String {
    let word = v.find(is_space).map_or("", |i| &v[..i]);
    let mut scheme = 0;
    if ["bearer", "basic", "token", "digest"].iter().any(|s| s.eq_ignore_ascii_case(word)) {
        let rest = v[word.len()..].trim_start_matches(is_space);
        if !rest.is_empty() {
            scheme = v.len() - rest.len();
        }
    }
    let (scheme, rest) = v.split_at(scheme);
    if !secret_value(rest) {
        return v.to_owned();
    }
    hit(true, unquote(rest));
    format!("{scheme}{MARK}")
}

fn named<'t>(cmd: &'t str, hit: Hit, depth: u32) -> Cow<'t, str> {
    // without a telling word no name is secret, and only values nested too deep to look at are taken out
    if !R.names.is_match(cmd) && memchr::memchr_iter(b'=', cmd.as_bytes()).count() < 6 - depth as usize {
        return Cow::Borrowed(cmd);
    }
    let a = replace(&R.colon, cmd, true, 3, |c| secret_name(&c[1]).then(|| format!("{}{}{}", &c[1], &c[2], value(&c[3], hit))));
    let b = replace(&R.assign, &a, true, 3, |c| {
        let (name, sep, v) = (&c[1], &c[2], &c[3]);
        if secret_name(name) || name.eq_ignore_ascii_case("key") && is_random(unquote(v)) {
            return Some(format!("{name}{sep}{}", value(v, hit)));
        }
        // the value can be an assignment itself: --data=token=x, -o "username=x,password=y"
        if !v.contains('=') {
            return None;
        }
        if depth < 4 {
            return Some(format!("{name}{sep}{}", named(v, hit, depth + 1)));
        }
        hit(true, unquote(v));
        Some(format!("{name}{sep}{MARK}"))
    });
    let c = replace(&R.flag, &b, true, 4, |c| secret_name(&c[2]).then(|| format!("{}{}{}{}", &c[1], &c[2], &c[3], value(&c[4], hit))));
    if c == cmd { Cow::Borrowed(cmd) } else { Cow::Owned(c.into_owned()) }
}

// --- positional ----------------------------------------------------------

fn positional<'t>(cmd: Cow<'t, str>, hit: Hit) -> Cow<'t, str> {
    let mut rules = 0u32;
    for m in R.places.find_overlapping_iter(cmd.as_ref()) {
        rules |= 1 << R.tries[m.pattern().as_usize()];
    }
    let mut cmd = cmd;
    for (i, re) in R.positional.iter().enumerate() {
        if rules & 1 << i == 0 {
            continue;
        }
        let new = replace(re, &cmd, false, 2, |c| {
            let v = &c[2];
            let secret = trim(v);
            if R.only_flags.is_match(v) || !secret_value(secret) {
                return None;
            }
            hit(true, unquote(secret));
            Some(format!("{}{MARK}{}", &c[1], &v[v.trim_end_matches(is_space).len()..]))
        });
        if let Cow::Owned(new) = new {
            cmd = Cow::Owned(new);
        }
    }
    cmd
}

// --- random --------------------------------------------------------------

/// share of neighbours in different classes: lower case, upper case, digit
fn hop_rate(a: &[u8]) -> f64 {
    let class = |c: u8| {
        if c >= b'a' {
            0
        } else if c >= b'A' {
            1
        } else {
            2
        }
    };
    a.windows(2).filter(|w| class(w[0]) != class(w[1])).count() as f64 / (a.len() as f64 - 1.0)
}

fn letters(s: &str) -> Vec<u8> {
    s.bytes().filter(u8::is_ascii_alphanumeric).collect()
}

/// Random strings switch between lower case, upper case and digits every other character, names and paths only
/// at word borders, and have separators there.
pub fn is_random(s: &str) -> bool {
    let all = letters(s);
    if all.len() < 16 {
        return false;
    }
    let has = |f: fn(&u8) -> bool| all.iter().any(f);
    let (lower, upper, digit) = (has(u8::is_ascii_lowercase), has(u8::is_ascii_uppercase), has(u8::is_ascii_digit));
    if all.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) || all.iter().all(|c| matches!(c, b'0'..=b'9' | b'A'..=b'F')) {
        return all.len() >= 32 && digit && (lower || upper);
    }
    let run = s.as_bytes().split(|c| !c.is_ascii_alphanumeric()).fold(&b""[..], |a, b| if b.len() > a.len() { b } else { a });
    if lower && upper && digit {
        return hop_rate(&all) >= if all.len() < 20 { 0.5 } else { 0.42 } || run.len() >= 20 && hop_rate(run) >= 0.3;
    }
    if lower && upper {
        return hop_rate(&all) >= 0.42 && !R.camel.is_match(std::str::from_utf8(&all).unwrap_or_default());
    }
    run.len() >= 20 && hop_rate(run) >= 0.18
}

fn random<'t>(cmd: &'t str, hit: Hit) -> Cow<'t, str> {
    if !R.random.is_match(cmd) {
        return Cow::Borrowed(cmd);
    }
    // 40 hex digits are a commit next to git, nix or a magnet link, and can be an api key elsewhere
    let commits = R.commits.is_match(cmd);
    let hex = |c: &u8| matches!(c, b'0'..=b'9' | b'a'..=b'f');
    let commit = |s: &str| s.len() >= 40 && s.as_bytes()[..40].iter().all(hex) && !s.as_bytes().get(40).is_some_and(hex);
    let secret = |s: &str| is_random(s) && !R.hash.is_match(s) && !(commits && commit(s));
    let (mut out, mut copied) = (String::new(), 0);
    for m in R.random.find_iter(cmd) {
        let mut units = 0;
        let before = cmd[..m.start()]
            .char_indices()
            .rev()
            .take_while(|(_, c)| {
                units += c.len_utf16();
                units <= 24
            })
            .last()
            .map_or(m.start(), |(i, _)| i);
        if R.hash_before.is_match(&cmd[before..m.start()]) {
            continue;
        }
        let s = m.as_str();
        // a path is judged by its parts, base64 as a whole
        let new = if !s.contains('/') || hop_rate(&letters(s)) >= 0.42 && !s.contains("/nix/store/") {
            if !secret(s) {
                continue;
            }
            hit(false, unquote(s));
            MARK.to_owned()
        } else {
            let mut prev = "";
            let parts: Vec<&str> = s
                .split('/')
                .map(|p| {
                    let taken = prev != "store" && secret(p);
                    prev = p;
                    if taken {
                        hit(false, unquote(p));
                        return MARK;
                    }
                    p
                })
                .collect();
            parts.join("/")
        };
        out.push_str(&cmd[copied..m.start()]);
        out.push_str(&new);
        copied = m.end();
    }
    if copied == 0 {
        return Cow::Borrowed(cmd);
    }
    out.push_str(&cmd[copied..]);
    Cow::Owned(out)
}

// -------------------------------------------------------------------------

fn tokens<'t>(cmd: &'t str, hit: Hit) -> Cow<'t, str> {
    let (mut out, mut copied, mut at) = (String::new(), 0, 0);
    while let Some(c) = R.tokens.captures_at(cmd, at) {
        let (start, end) = c.get(1).or(c.get(0)).map_or((0, 0), |m| (m.start(), m.end()));
        hit(true, unquote(&cmd[start..end]));
        out.push_str(&cmd[copied..start]);
        out.push_str(MARK);
        (copied, at) = (end, end);
    }
    if copied == 0 {
        return Cow::Borrowed(cmd);
    }
    out.push_str(&cmd[copied..]);
    Cow::Owned(out)
}

pub fn redact(cmd: &str, hit: Hit) -> String {
    let a = tokens(cmd, hit);
    let b = named(&a, hit, 0);
    let c = positional(b, hit);
    random(&c, hit).into_owned()
}

/// worth looking for elsewhere: not "root" or "postgres", which are passwords and ordinary words
fn distinctive(v: &str) -> bool {
    let n = len16(v);
    n >= 12 || n >= 8 && !v.bytes().all(|c| c.is_ascii_lowercase())
}

/// a command without its credentials, and what the other commands need to know about it
pub struct Clean {
    /// after the rules that look at one command
    own: String,
    /// what they found by more than its looks
    values: Vec<String>,
    /// `own` without the values found in other commands, if it had any
    again: Option<String>,
    /// hash of the first word
    pub word: u64,
    pub syntax: bool,
    /// a password for all we know, unless the first word is a program
    odd: bool,
    round: u32,
}

impl Clean {
    fn new(cmd: &str) -> Clean {
        let mut values = Vec::new();
        let own = redact(cmd, &mut |sure, v| {
            if sure && !v.contains(is_space) && distinctive(v) {
                values.push(v.to_owned());
            }
        });
        Clean { own, values, again: None, word: 0, syntax: false, odd: false, round: 0 }
    }

    /// the "repeat" rule
    fn look_for(&mut self, values: &AhoCorasick) {
        self.again = values.is_match(&self.own).then(|| {
            let (mut out, mut at) = (String::with_capacity(self.own.len()), 0);
            for m in values.find_iter(&self.own) {
                out.push_str(&self.own[at..m.start()]);
                out.push_str(MARK);
                at = m.end();
            }
            out + &self.own[at..]
        });
        let word = self.command_word();
        let (hash, odd, syntax) = (hash64(word.as_bytes()), !is_program(word), has_syntax(self.text()));
        (self.word, self.odd, self.syntax) = (hash, odd && !syntax, syntax);
    }

    pub fn text(&self) -> &str {
        self.again.as_ref().unwrap_or(&self.own)
    }

    pub fn command_word(&self) -> &str {
        command_word(self.text())
    }

    /// A password typed at a prompt that was not there is a command line like any other, except that its first word
    /// never worked. `known` says which words did; a line starting with another one is kept only if it has syntax.
    /// Costs the typos and some one-off program names.
    pub fn is_stray(&self, known: impl Fn(u64) -> bool) -> bool {
        self.odd && !known(self.word)
    }
}

/// what became of every command, so that the next import only looks at new ones
#[derive(Default)]
pub struct Cache {
    commands: IdMap<Clean>,
    /// secrets found in any of them, the longest first
    values: Vec<String>,
    round: u32,
}

impl Cache {
    /// the commands without their credentials, in the same order. Forgets those that are not in the list
    pub fn update<'c>(&mut self, commands: impl Iterator<Item = &'c str>) -> Vec<&Clean> {
        self.round += 1;
        let (mut ids, mut new) = (Vec::with_capacity(commands.size_hint().0), Vec::new());
        for cmd in commands {
            let id = hash64(cmd.as_bytes());
            ids.push(id);
            match self.commands.get_mut(&id) {
                Some(c) => c.round = self.round,
                None => new.push((id, cmd)),
            }
        }
        new.sort_unstable();
        new.dedup();
        self.commands.retain(|_, c| c.round == self.round);
        let chunks: Vec<&[(u64, &str)]> = new.chunks(256).collect();
        let done = par_map(threads(new.len()), &chunks, |chunk| chunk.iter().map(|(_, cmd)| Clean::new(cmd)).collect::<Vec<_>>());
        for ((id, _), clean) in new.iter().zip(done.into_iter().flatten()) {
            self.commands.insert(*id, Clean { round: self.round, ..clean });
        }

        let mut values: Vec<String> = self.commands.values().flat_map(|c| &c.values).cloned().collect();
        // the longest first, so that a value is not cut by another one inside it
        values.sort_unstable_by(|a, b| (len16(b), a).cmp(&(len16(a), b)));
        values.dedup();
        let any = AhoCorasickBuilder::new().match_kind(MatchKind::LeftmostFirst).build(&values).unwrap();
        if values == self.values {
            for (id, _) in &new {
                self.commands.entry(*id).and_modify(|c| c.look_for(&any));
            }
        } else {
            let mut all: Vec<&mut Clean> = self.commands.values_mut().collect();
            let size = all.len().div_ceil(threads(all.len())).max(1);
            std::thread::scope(|s| {
                all.chunks_mut(size).for_each(|part| {
                    s.spawn(|| part.iter_mut().for_each(|c| c.look_for(&any)));
                })
            });
            self.values = values;
        }
        ids.iter().map(|id| &self.commands[id]).collect()
    }
}

fn threads(commands: usize) -> usize {
    if commands < 1_000 { 1 } else { std::thread::available_parallelism().map_or(4, |n| n.get().min(8)) }
}

const GRAMMAR: [&str; 18] = [".", "[", "[[", "((", "{", "!", "if", "for", "while", "until", "case", "select", "repeat", "function", "time", "source", "export", "sudo"];

/// first word of the first command in the line, without sudo
pub fn command_word(cmd: &str) -> &str {
    let word = |s: &str| s.find(|c| is_space(c) || matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')')).unwrap_or(s.len());
    let cmd = trim(cmd);
    if let Some(rest) = cmd.strip_prefix("sudo") {
        let arg = rest.trim_start_matches(is_space);
        let spaces = rest[..rest.len() - arg.len()].chars().count();
        if spaces > 0 && !arg.starts_with('-') {
            return &arg[..word(arg)];
        }
        if spaces > 1 {
            return "";
        }
    }
    &cmd[..word(cmd)]
}

/// has options, paths or redirections: a passphrase does not
pub fn has_syntax(cmd: &str) -> bool {
    let mut rest = trim(cmd);
    while let Some(i) = rest.find(is_space) {
        rest = &rest[i..];
        rest = &rest[rest.chars().next().map_or(1, char::len_utf8)..];
        let b = rest.as_bytes();
        let option = match b {
            [b'-', b'-', c, ..] | [b'-', c, ..] => c.is_ascii_alphabetic(),
            _ => false,
        };
        if option || matches!(b.first(), Some(b'|' | b'<' | b'>')) {
            return true;
        }
        let word = &b[..rest.find(is_space).unwrap_or(rest.len())];
        if word.windows(2).any(|w| w[1] == b'/' && (w[0].is_ascii_alphanumeric() || matches!(w[0], b'_' | b'~' | b'.'))) {
            return true;
        }
    }
    false
}

/// shell grammar, a path or an assignment
fn is_program(word: &str) -> bool {
    let name = word.split('=').next().unwrap_or_default();
    let assigns = word.contains('=') && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    assigns || GRAMMAR.contains(&word) || R.path.is_match(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet(cmd: &str) -> String {
        redact(cmd, &mut |_, _| {})
    }

    #[test]
    fn credentials_go_and_the_command_stays() {
        // the full list of cases runs against the TypeScript version in compare/redact.ts
        for (cmd, want) in [
            ("export WANDB_API_KEY=Tr0ub4dor", "export WANDB_API_KEY=[redacted]"),
            ("DB_PASSWORD='two words' ./run.sh --fast", "DB_PASSWORD=[redacted] ./run.sh --fast"),
            ("curl -H 'X-Auth-Token: Tr0ub4dor' https://x.y/z", "curl -H 'X-Auth-Token: [redacted]' https://x.y/z"),
            ("curl -d '{\"user\":\"me\",\"password\":\"Tr0ub4dor\"}' x", "curl -d '{\"user\":\"me\",\"password\":[redacted]}' x"),
            ("sudo mount -t cifs //nas/x /mnt -o \"username=me,password=Tr0ub4dor\"", "sudo mount -t cifs //nas/x /mnt -o \"username=me,password=[redacted]\""),
            ("psql postgres://me:Tr0ub4dor@1@db:5432/x", "psql postgres://me:[redacted]@db:5432/x"),
            ("curl -sS -u me:Tr0ub4dor https://x.y", "curl -sS -u me:[redacted] https://x.y"),
            ("sshpass -pTr0ub4dor ssh me@host", "sshpass -p[redacted] ssh me@host"),
            ("echo  'pipe|in it'|sudo -S reboot", "echo [redacted]|sudo -S reboot"),
            ("sudo -S ls <<< Tr0ub4dor", "sudo -S ls <<< [redacted]"),
            ("nmcli con modify x wifi-sec.psk \"Tr0ub4dor\"", "nmcli con modify x wifi-sec.psk [redacted]"),
            ("a=b=c=d=e=f=g", "a=b=c=d=e=[redacted]"),
            ("docker run -p 8080:80 -e A=b nginx", "docker run -p 8080:80 -e A=b nginx"),
            ("foo --password-file ~/.secret --token-type jwt --max-tokens 4096", "foo --password-file ~/.secret --token-type jwt --max-tokens 4096"),
            ("PWD=/tmp make", "PWD=/tmp make"),
        ] {
            assert_eq!(quiet(cmd), want);
        }
    }

    #[test]
    fn a_pasted_blob_does_not_take_forever() {
        for blob in ["a", "a-", "x=", "a:", "'\\\\", "b |", "/a", "a://", "1", " ", "\t|"] {
            let t = std::time::Instant::now();
            quiet(&format!("echo {}\nE", blob.repeat(20_000 / blob.len())));
            assert!(t.elapsed().as_millis() < 2_000, "{blob:?} {:?}", t.elapsed());
        }
    }

    #[test]
    fn a_value_that_was_secret_once_is_redacted_everywhere() {
        let mut cache = Cache::default();
        let mut run = |cmds: &[&str]| cache.update(cmds.iter().copied()).iter().map(|c| c.text().to_owned()).collect::<Vec<_>>();
        assert_eq!(run(&["Tr0ub4dor", "./connect Tr0ub4dor", "cd root", "cd root"]), ["Tr0ub4dor", "./connect Tr0ub4dor", "cd root", "cd root"]);
        // what is found later counts for what is known already, and the other way round
        let out = run(&["sshpass -p Tr0ub4dor ssh h", "Tr0ub4dor", "./connect Tr0ub4dor", "mysql://root:root@db", "cd root"]);
        assert_eq!(out, ["sshpass -p [redacted] ssh h", MARK, "./connect [redacted]", "mysql://root:[redacted]@db", "cd root"]);
        assert_eq!(run(&["./connect Tr0ub4dor"]), ["./connect Tr0ub4dor"]);
    }

    #[test]
    fn a_mistyped_password_is_not_a_command() {
        let known = ["ls", "git"].map(|w| hash64(w.as_bytes()));
        let mut cache = Cache::default();
        let mut stray = |s: &str| cache.update([s].into_iter())[0].is_stray(|w| known.contains(&w));
        for s in ["Tr0ub4dor", MARK, "hunter2", "correct horse battery staple", "pa$$;word", "it's a secret", "gti status", "; ls"] {
            assert!(stray(s), "{s}");
        }
        for s in ["ls", "git status", "ls;pwd", "./run.sh", "~/bin/x y", "A=b", "waybar -c x", "sudo -i", "for i in 1 2; do ls; done"] {
            assert!(!stray(s), "{s}");
        }
    }
}
