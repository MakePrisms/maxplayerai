//! Client-side redaction of a bug report (docs/specs/maxplayer-report.md §4).
//!
//! The report is built from structured data the CLI already holds (version, doctor rows, job store
//! rows, the error ring); key files, wallet databases, seed material and environment variables are
//! never read for it. What is left can still carry a secret by accident, inside an error message or
//! a doctor detail, so every string in the payload goes through [`Redactor::scrub`] before the user
//! sees the preview. The registration service runs the same scrub again and logs a hit as
//! `client_redaction_miss`, so a pattern missing here is something we hear about.
//!
//! Replaced values become `[redacted:<kind>]`; home paths become `~`. Kept on purpose: 64-hex values
//! (pubkeys and event ids are what triage needs; private keys are never collected), sats amounts,
//! and mint and relay URLs (only their userinfo and secret-named query values are replaced).
//!
//! No regex engine: the matchers below are small, explicit scanners over words, which keeps the
//! rules readable next to their tests and adds no dependency to the binary.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

/// Every kind a report counts, always all present in `redactions` (zeros included) so the payload
/// has one fixed shape.
pub const KINDS: &[&str] = &[
    "nsec",
    "cashu_token",
    "lightning",
    "bearer",
    "api_token",
    "url_secret",
    "email",
    "path",
];

/// How many values of each kind were replaced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts(BTreeMap<String, u64>);

impl Counts {
    pub fn add(&mut self, kind: &str) {
        *self.0.entry(kind.to_owned()).or_default() += 1;
    }

    pub fn get(&self, kind: &str) -> u64 {
        self.0.get(kind).copied().unwrap_or(0)
    }

    #[cfg(test)]
    pub fn total(&self) -> u64 {
        self.0.values().sum()
    }

    /// Add every count of `other` (an error-ring entry's own counts, made when it was recorded).
    pub fn merge(&mut self, other: &BTreeMap<String, u64>) {
        for (kind, n) in other {
            *self.0.entry(kind.clone()).or_default() += n;
        }
    }

    /// Only the non-zero counts, as stored with an error-ring entry.
    pub fn nonzero(&self) -> BTreeMap<String, u64> {
        self.0
            .iter()
            .filter(|(_, n)| **n > 0)
            .map(|(k, n)| (k.clone(), *n))
            .collect()
    }

    /// The payload's `redactions` object: every kind in [`KINDS`], zeros included.
    pub fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        for kind in KINDS {
            map.insert((*kind).to_owned(), Value::from(self.get(kind)));
        }
        Value::Object(map)
    }
}

fn placeholder(kind: &str) -> String {
    format!("[redacted:{kind}]")
}

/// Scrubs strings for one home: `home_dir` (the user's `$HOME`) is replaced with `~` on top of the
/// generic `/home/<name>` and `/Users/<name>` rules.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    home_dir: Option<String>,
}

impl Redactor {
    pub fn new(home_dir: Option<&Path>) -> Self {
        let home_dir = home_dir
            .and_then(Path::to_str)
            .map(|h| h.trim_end_matches('/').to_owned())
            // `/` or an empty $HOME would turn every absolute path into `~`.
            .filter(|h| h.len() > 1);
        Self { home_dir }
    }

    /// The redactor for this process: `$HOME` as the home directory. Reads only `HOME`, never any
    /// other variable, and never puts it in the payload.
    pub fn for_this_user() -> Self {
        Self::new(std::env::var_os("HOME").as_deref().map(Path::new))
    }

    /// Every rule of §4 over one string.
    pub fn scrub(&self, text: &str, counts: &mut Counts) -> String {
        let text = self.scrub_paths(text, counts);
        scrub_words(&text, counts)
    }

    /// [`Self::scrub`] over every string in `value` (object keys are left alone: they are the
    /// payload's own field names).
    pub fn scrub_json(&self, value: &mut Value, counts: &mut Counts) {
        match value {
            Value::String(text) => *text = self.scrub(text, counts),
            Value::Array(items) => items.iter_mut().for_each(|v| self.scrub_json(v, counts)),
            Value::Object(map) => map.values_mut().for_each(|v| self.scrub_json(v, counts)),
            _ => {}
        }
    }

    fn scrub_paths(&self, text: &str, counts: &mut Counts) -> String {
        let mut text = text.to_owned();
        if let Some(home) = &self.home_dir {
            text = replace_home(&text, home, counts);
        }
        for prefix in ["/home/", "/Users/"] {
            text = replace_user_dirs(&text, prefix, counts);
        }
        text
    }
}

/// A character that can continue a path component, so `/home/al` is not a prefix of `/home/alice`.
fn path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

fn replace_home(text: &str, home: &str, counts: &mut Counts) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(home) {
        let before = rest[..at].chars().next_back();
        let after = rest[at + home.len()..].chars().next();
        let starts = before.is_none_or(|c| !path_char(c) && c != '/');
        let ends = after.is_none_or(|c| !path_char(c));
        out.push_str(&rest[..at]);
        if starts && ends {
            out.push('~');
            counts.add("path");
        } else {
            out.push_str(home);
        }
        rest = &rest[at + home.len()..];
    }
    out.push_str(rest);
    out
}

/// `/home/<name>` and `/Users/<name>` → `~`. Only at the start of a path: inside a URL
/// (`https://host/home/x`) the slash follows a host character and is left alone.
fn replace_user_dirs(text: &str, prefix: &str, counts: &mut Counts) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(prefix) {
        let before = rest[..at].chars().next_back();
        let name_len = rest[at + prefix.len()..]
            .char_indices()
            .find(|(_, c)| !path_char(*c))
            .map(|(i, _)| i)
            .unwrap_or(rest.len() - at - prefix.len());
        let starts = before.is_none_or(|c| !path_char(c) && c != '/' && c != ':');
        out.push_str(&rest[..at]);
        if starts && name_len > 0 {
            out.push('~');
            counts.add("path");
            rest = &rest[at + prefix.len() + name_len..];
        } else {
            out.push_str(prefix);
            rest = &rest[at + prefix.len()..];
        }
    }
    out.push_str(rest);
    out
}

/// Characters that end a word. `=` and `:` are not among them: a URL keeps its query and port, and
/// plain words are split on them later ([`scrub_plain`]).
fn separator(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '`' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '|'
        )
}

/// Where a `Authorization:` / `Bearer` marker leaves the next word.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Auth {
    None,
    /// After `Authorization:`: the next word is the scheme (`Bearer`, `Nostr`, …) or the value.
    Header,
    /// After a scheme word: the next word is the credential.
    Value,
}

fn scrub_words(text: &str, counts: &mut Counts) -> String {
    let mut out = String::with_capacity(text.len());
    let mut auth = Auth::None;
    let mut word_start: Option<usize> = None;
    for (i, c) in text.char_indices() {
        if separator(c) {
            if let Some(start) = word_start.take() {
                out.push_str(&scrub_word(&text[start..i], &mut auth, counts));
            }
            out.push(c);
        } else if word_start.is_none() {
            word_start = Some(i);
        }
    }
    if let Some(start) = word_start {
        out.push_str(&scrub_word(&text[start..], &mut auth, counts));
    }
    out
}

fn is_auth_scheme(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "bearer" | "basic" | "nostr" | "token" | "digest"
    )
}

/// A credential after a `Bearer`/`Authorization:` marker: long enough and made of token
/// characters, so the prose "the bearer of bad news" keeps its last word.
fn looks_like_credential(word: &str) -> bool {
    word.len() >= 12
        && word.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '+' | '/' | '=' | '-')
        })
}

fn scrub_word(word: &str, auth: &mut Auth, counts: &mut Counts) -> String {
    let (core, tail) = split_trailing_punctuation(word);
    match *auth {
        Auth::Header if core == ":" => return word.to_owned(),
        Auth::Header if is_auth_scheme(core) => {
            *auth = Auth::Value;
            return word.to_owned();
        }
        Auth::Header | Auth::Value => {
            *auth = Auth::None;
            if looks_like_credential(core) {
                counts.add("bearer");
                return format!("{}{tail}", placeholder("bearer"));
            }
        }
        Auth::None => {}
    }
    let lower = core.to_ascii_lowercase();
    let marker = lower.trim_start_matches('-');
    if marker == "authorization:" || marker == "authorization" {
        *auth = Auth::Header;
        return word.to_owned();
    }
    if lower == "bearer" {
        *auth = Auth::Value;
        return word.to_owned();
    }
    if core.contains("://") {
        return format!("{}{tail}", scrub_url(core, counts));
    }
    // The whole word first: a Cashu token ends in base64 `=` padding that the split below would
    // leave behind.
    if let Some(kind) = token_kind(core) {
        counts.add(kind);
        return format!("{}{tail}", placeholder(kind));
    }
    format!("{}{tail}", scrub_plain(core, counts))
}

/// Sentence punctuation after a word (`…token sk-abc.`) is not part of the value.
fn split_trailing_punctuation(word: &str) -> (&str, &str) {
    let core = word.trim_end_matches(['.', '!', '?']);
    (core, &word[core.len()..])
}

/// A word that is not a URL, split on `=` and `:` so `key=nsec1…` and `lightning:lnbc…` expose the
/// value to the token matchers.
fn scrub_plain(word: &str, counts: &mut Counts) -> String {
    let mut out = String::with_capacity(word.len());
    let mut start = 0;
    for (i, c) in word.char_indices() {
        if c == '=' || c == ':' {
            out.push_str(&scrub_token(&word[start..i], counts));
            out.push(c);
            start = i + c.len_utf8();
        }
    }
    out.push_str(&scrub_token(&word[start..], counts));
    out
}

fn scrub_token(piece: &str, counts: &mut Counts) -> String {
    match token_kind(piece) {
        Some(kind) => {
            counts.add(kind);
            placeholder(kind)
        }
        None => piece.to_owned(),
    }
}

const LIGHTNING_PREFIXES: &[&str] = &[
    "lnbcrt", "lnbc", "lntbs", "lntb", "lnsb", "lno1", "lni1", "lnr1",
];
const API_TOKEN_PREFIXES: &[&str] = &[
    "sk-ant-",
    "github_pat_",
    "ghp_",
    "gho_",
    "whsec_",
    "sk-",
    "re_",
];

fn token_kind(piece: &str) -> Option<&'static str> {
    if piece.len() < 8 {
        return None;
    }
    let lower = piece.to_ascii_lowercase();
    let alnum = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric());
    if (lower.starts_with("nsec1") || lower.starts_with("ncryptsec1"))
        && piece.len() >= 20
        && alnum(piece)
    {
        return Some("nsec");
    }
    if (piece.starts_with("cashuA") || piece.starts_with("cashuB")) && piece.len() >= 20 {
        return Some("cashu_token");
    }
    if piece.len() >= 20 && alnum(piece) && LIGHTNING_PREFIXES.iter().any(|p| lower.starts_with(p))
    {
        return Some("lightning");
    }
    if is_api_token(piece) {
        return Some("api_token");
    }
    if is_email(piece) {
        return Some("email");
    }
    None
}

/// A known token prefix followed by at least 16 token characters, one of them a digit: a real key
/// (`sk-ant-api03-…`, `ghp_…`, `re_…`) passes, an identifier such as `re_run_the_build_later` does
/// not.
fn is_api_token(piece: &str) -> bool {
    let body = if let Some(rest) = piece.strip_prefix("xox") {
        // Slack: xoxb-, xoxp-, xoxa-, xoxr-, xoxs-.
        let mut chars = rest.chars();
        match (chars.next(), chars.next()) {
            (Some(c), Some('-')) if c.is_ascii_lowercase() => &rest[2..],
            _ => return false,
        }
    } else {
        match API_TOKEN_PREFIXES.iter().find(|p| piece.starts_with(**p)) {
            Some(prefix) => &piece[prefix.len()..],
            None => return false,
        }
    };
    body.len() >= 16
        && body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && body.chars().any(|c| c.is_ascii_digit())
}

fn is_email(piece: &str) -> bool {
    let Some((local, domain)) = piece.split_once('@') else {
        return false;
    };
    if local.is_empty() || domain.contains('@') {
        return false;
    }
    let local_ok = local
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-'));
    let labels: Vec<&str> = domain.split('.').collect();
    let domain_ok = labels.len() >= 2
        && labels
            .iter()
            .all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        && labels
            .last()
            .is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()));
    local_ok && domain_ok
}

/// Query parameter names whose value is a secret: `token`, `key`, `secret`, `sig`, `password`, or a
/// name ending in one of them after `_`/`-` (`api_key`, `access-token`).
fn secret_param(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["token", "key", "secret", "sig", "password"]
        .iter()
        .any(|w| name == *w || name.ends_with(&format!("_{w}")) || name.ends_with(&format!("-{w}")))
}

/// A URL keeps its scheme, host, port and path; userinfo and secret-named query values go.
fn scrub_url(url: &str, counts: &mut Counts) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_owned();
    };
    let (prefix, rest) = url.split_at(scheme_end + 3);
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let mut out = prefix.to_owned();
    match authority.rfind('@') {
        Some(at) => {
            counts.add("url_secret");
            out.push_str(&placeholder("url_secret"));
            out.push_str(&authority[at..]);
        }
        None => out.push_str(authority),
    }
    let Some(q) = tail.find('?') else {
        out.push_str(tail);
        return out;
    };
    out.push_str(&tail[..=q]);
    let after = &tail[q + 1..];
    let (query, fragment) = after.split_at(after.find('#').unwrap_or(after.len()));
    let pairs: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((name, value)) if secret_param(name) && !value.is_empty() => {
                counts.add("url_secret");
                format!("{name}={}", placeholder("url_secret"))
            }
            _ => pair.to_owned(),
        })
        .collect();
    out.push_str(&pairs.join("&"));
    out.push_str(fragment);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scrub(text: &str) -> (String, Counts) {
        let mut counts = Counts::default();
        let out = Redactor::new(Some(Path::new("/home/alice"))).scrub(text, &mut counts);
        (out, counts)
    }

    /// One vector per pattern of §4: the value is gone, the context around it is kept, and the
    /// count names the kind.
    #[test]
    fn every_pattern_is_replaced_and_counted() {
        let nsec = "nsec1vl029mgpspedva04g90vltkh6fvh240zqtv9k0t9af8935ke9laqsnlfe5";
        let ncryptsec = "ncryptsec1qgg9947rlpvqu76pj5ecreduf9jxhselq2nae2kghhvd5g7dgjtcxfqtd67p9m0w57lspw8gsq6yphnm8623nsl8xn9j4jdzz84zm3frztj3z7s35vpzmqf6ksu8r89qk5z2zxfmu5gv8th8wclt0h4p";
        let cases: &[(&str, &str, &str)] = &[
            (
                &format!("key was {nsec} oops"),
                "key was [redacted:nsec] oops",
                "nsec",
            ),
            (&format!("enc {ncryptsec}"), "enc [redacted:nsec]", "nsec"),
            (
                "token cashuAeyJ0b2tlbiI6W3sibWludCI6Imh0dHBzOi8vbWludC5leGFtcGxlIn1dfQ== failed",
                "token [redacted:cashu_token] failed",
                "cashu_token",
            ),
            (
                "v4 cashuBo2FteCJodHRwczovL21pbnQuZXhhbXBsZS5jb20vdjEvYWJj done",
                "v4 [redacted:cashu_token] done",
                "cashu_token",
            ),
            (
                "pay lnbc10u1pjq8v6dpp5qqqsyqcyq5rqwzqfqqqsyqcyq5rqwzqfqqqsyqcyq5rqwzqfqypq now",
                "pay [redacted:lightning] now",
                "lightning",
            ),
            (
                "invoice=lightning:lntb2500n1pjqxyzpp5abcdefghijklmnopqrstuvwxyz0123456789",
                "invoice=lightning:[redacted:lightning]",
                "lightning",
            ),
            (
                "offer lno1pqps7sjqpgtyzm3qv4uxzmtsd3jjqer9wd3hy6tsw35k7msjzfpy7nz5yqcnygrfdej82um5wf5k2uckyypwa3eyt44h6txtxquqh7lz5djge4afgfjn7k4rgrkuag0jsd5xvxg now",
                "offer [redacted:lightning] now",
                "lightning",
            ),
            (
                "curl -H Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abc",
                "curl -H Authorization: Bearer [redacted:bearer]",
                "bearer",
            ),
            (
                "\"Authorization\": \"Nostr eyJpZCI6ImFiYyIsInB1YmtleSI6ImRlZiJ9\"",
                "\"Authorization\": \"Nostr [redacted:bearer]\"",
                "bearer",
            ),
            (
                "bearer Zm9vYmFyYmF6cXV4MTIzNDU2",
                "bearer [redacted:bearer]",
                "bearer",
            ),
            (
                "ANTHROPIC key sk-ant-api03-AbCdEf0123456789xyzXYZ rejected",
                "ANTHROPIC key [redacted:api_token] rejected",
                "api_token",
            ),
            (
                "openai sk-proj4f9a8b7c6d5e4f3a2b1c",
                "openai [redacted:api_token]",
                "api_token",
            ),
            (
                "gh ghp_16C7e42F292c6912E7710c838347Ae178B4a.",
                "gh [redacted:api_token].",
                "api_token",
            ),
            (
                "gho_16C7e42F292c6912E7710c838347Ae178B4a",
                "[redacted:api_token]",
                "api_token",
            ),
            (
                "github_pat_11ABCDEFG0123456789_abcdefghijklmnop",
                "[redacted:api_token]",
                "api_token",
            ),
            (
                "RESEND=re_123456789abcdefghijkl",
                "RESEND=[redacted:api_token]",
                "api_token",
            ),
            (
                "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
                "[redacted:api_token]",
                "api_token",
            ),
            (
                "slack xoxb-1234567890-0987654321-AbCdEfGh",
                "slack [redacted:api_token]",
                "api_token",
            ),
            (
                "fetch https://bob:hunter2@git.example.com/repo.git failed",
                "fetch https://[redacted:url_secret]@git.example.com/repo.git failed",
                "url_secret",
            ),
            (
                "GET https://api.example.com/v1/x?token=abc123&page=2#top",
                "GET https://api.example.com/v1/x?token=[redacted:url_secret]&page=2#top",
                "url_secret",
            ),
            (
                "https://h.example/cb?api_key=K1&sig=S2&password=P3&access-token=T4&keyring=ok",
                "https://h.example/cb?api_key=[redacted:url_secret]&sig=[redacted:url_secret]&password=[redacted:url_secret]&access-token=[redacted:url_secret]&keyring=ok",
                "url_secret",
            ),
            (
                "mail bob.smith+mp@example.co.uk about it",
                "mail [redacted:email] about it",
                "email",
            ),
            (
                "mailto:ops@maxplayer.ai",
                "mailto:[redacted:email]",
                "email",
            ),
            (
                "open /home/alice/.maxplayer/config.toml: denied",
                "open ~/.maxplayer/config.toml: denied",
                "path",
            ),
            ("cwd=/Users/bob/src/x", "cwd=~/src/x", "path"),
            ("/home/carol", "~", "path"),
        ];
        for (input, want, kind) in cases {
            let (out, counts) = scrub(input);
            assert_eq!(&out, want, "input {input}");
            assert!(
                counts.get(kind) >= 1,
                "{kind} counted for {input}: {counts:?}"
            );
        }
    }

    /// What triage needs stays: pubkeys and event ids (64-hex), sats amounts, mint and relay URLs,
    /// npubs, versions, and prose that merely mentions a keyword.
    #[test]
    fn the_keep_list_is_untouched() {
        for text in [
            "seller 3bf0c63fcb93463407af97a5e5ee64fa883d107ef9e558472c4eb9aaaefa459d paid 100 sats",
            "event 5c83da77af1dec6d7289834998ad7aafbd9e2191396d75ec3cc27f5a77226f36",
            "mint https://mint.minibits.cash/Bitcoin unreachable",
            "relay wss://relay.maxplayer.ai closed",
            "npub180cvv07tjdrrgpa0j7j7tmnyl2yr6yr7l8j4s3evf6u64th6gkwsyjh6w6",
            "maxplayer 0.8.6 (4602ed15) on linux x86_64",
            "the bearer of bad news",
            "the token expired; run maxplayer account link",
            "re_run_the_build_later and sk-learn",
            "https://www.maxplayer.ai/home/docs?page=2",
            "price_sats=250 amount=21",
            "maxplayer@latest",
            "[redacted:nsec] [redacted:email]",
        ] {
            let (out, counts) = scrub(text);
            assert_eq!(out, text);
            assert_eq!(counts.total(), 0, "{text}: {counts:?}");
        }
    }

    #[test]
    fn home_dir_only_matches_whole_components() {
        let redactor = Redactor::new(Some(Path::new("/srv/agents/al")));
        let mut counts = Counts::default();
        assert_eq!(
            redactor.scrub("/srv/agents/al/x and /srv/agents/alice/y", &mut counts),
            "~/x and /srv/agents/alice/y"
        );
        assert_eq!(counts.get("path"), 1);
        // A root or empty $HOME never turns every path into `~`.
        let mut counts = Counts::default();
        assert_eq!(
            Redactor::new(Some(Path::new("/"))).scrub("/etc/x", &mut counts),
            "/etc/x"
        );
    }

    #[test]
    fn scrub_json_walks_values_and_leaves_keys() {
        let mut value = serde_json::json!({
            "email": "a@b.example",
            "nested": [{"m": "nsec1vl029mgpspedva04g90vltkh6fvh240zqtv9k0t9af8935ke9laqsnlfe5"}],
            "n": 5,
        });
        let mut counts = Counts::default();
        Redactor::default().scrub_json(&mut value, &mut counts);
        assert_eq!(value["email"], "[redacted:email]");
        assert_eq!(value["nested"][0]["m"], "[redacted:nsec]");
        assert_eq!(value["n"], 5);
        let json = counts.to_json();
        assert_eq!(json.as_object().unwrap().len(), KINDS.len());
        assert_eq!(json["email"], 1);
        assert_eq!(json["path"], 0);
    }

    /// Scrubbing twice changes nothing more: the ring stores redacted messages, and the payload
    /// scrubs them again.
    #[test]
    fn scrub_is_idempotent() {
        let text = "key nsec1vl029mgpspedva04g90vltkh6fvh240zqtv9k0t9af8935ke9laqsnlfe5 at /home/alice/x by a@b.example via https://u:p@h.example/?token=t";
        let (once, _) = scrub(text);
        let (twice, counts) = scrub(&once);
        assert_eq!(once, twice);
        assert_eq!(counts.total(), 0);
    }
}
