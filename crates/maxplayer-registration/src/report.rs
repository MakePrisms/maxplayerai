//! Agent-filed bug reports (docs/specs/maxplayer-report.md §3, §4, §6, §9) and the seller
//! daemon's automatic reports (§12): payload validation, the server's own redaction pass, the
//! fingerprint and the `rpt_<ULID>` id.
//!
//! The client redacts before it shows the user the payload; the server runs the same pattern
//! scrub again (§4) and stores only the result, so a client bug never puts a secret in the
//! database. A hit here means the client missed something, and is logged by kind and count
//! (`client_redaction_miss`), never with the value.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The only payload version this service accepts (§3).
pub const PAYLOAD_VERSION: u64 = 1;
/// `summary` is a short sentence written by the agent; anything longer belongs in `errors`.
pub const MAX_SUMMARY_CHARS: usize = 2000;
/// §3: "the one chosen error, or the last 5 from the ring".
pub const MAX_ERRORS: usize = 5;
/// §12.3/§12.5: an automatic report carries at most 200 daemon console lines. Their total size
/// is bounded by the 64 KiB body limit, not checked separately here.
pub const MAX_LOG_TAIL_LINES: usize = 200;
/// §6: reports are kept 180 days, then removed by the cleanup task.
pub const RETENTION_DAYS: i64 = 180;
/// Internal triage states (§6). `new` is what every report starts as.
pub const STATUSES: [&str; 5] = ["new", "triaged", "fixed", "wontfix", "duplicate"];

// ---------------------------------------------------------------- payload (§3)
//
// These types only validate: the stored payload is the client's JSON itself (after the scrub),
// so a field the client sends as `null` stays `null`. `deny_unknown_fields` on the top level and
// on every fixed sub-object; `job.content` and `redactions` are open by design.

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)] // validation only, see above
struct Payload {
    v: u64,
    /// What the report is (§3). Absent (every client before it existed, and bug reports since): a bug.
    #[serde(default)]
    kind: Option<Kind>,
    summary: String,
    client: Client,
    #[serde(default)]
    home: Option<Home>,
    #[serde(default)]
    doctor: Option<Vec<DoctorCheck>>,
    #[serde(default)]
    job: Option<Job>,
    #[serde(default)]
    errors: Option<Vec<ErrorEntry>>,
    /// Kind -> count of what the client replaced (§4). Kinds are the client's to name.
    #[serde(default)]
    redactions: Option<BTreeMap<String, u64>>,
    /// The seller daemon's recent console lines (§12.3), already redacted by the client. Scrubbed
    /// again like every other string; at most [`MAX_LOG_TAIL_LINES`].
    #[serde(default)]
    log_tail: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Bug,
    Feedback,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct Client {
    version: String,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    os: Option<String>,
    #[serde(default)]
    arch: Option<String>,
    #[serde(default)]
    install: Option<String>,
    /// `cli`, `mcp` or `daemon` (§12.3). Free text: not checked, so a new client surface needs
    /// no server change.
    #[serde(default)]
    surface: Option<String>,
    #[serde(default)]
    mcp_client: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct Home {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    relay: Option<String>,
    #[serde(default)]
    mint: Option<String>,
    #[serde(default)]
    nix: Option<bool>,
    #[serde(default)]
    daemon_running: Option<bool>,
}

/// One `maxplayer doctor` check. `status` and `hint` are not in the spec's example: doctor has
/// four outcomes (pass/skip/warn/fail) and a fix hint, which `ok` alone cannot carry.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct DoctorCheck {
    check: String,
    ok: bool,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    hint: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct Job {
    id: String,
    #[serde(default)]
    event_ids: Option<Vec<String>>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    review: Option<String>,
    #[serde(default)]
    seller: Option<String>,
    #[serde(default)]
    price_sats: Option<u64>,
    /// The job prompt and delivery text, only with `--include-job-content` (§3).
    #[serde(default)]
    content: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct ErrorEntry {
    id: String,
    at: i64,
    command: String,
    code: String,
    #[serde(default)]
    message: Option<String>,
}

/// Why a report body was refused. Each maps to one stable API error code.
#[derive(Debug, PartialEq, Eq)]
pub enum Invalid {
    /// Not JSON, or not the v1 shape (unknown field, wrong type, missing field), or more than
    /// [`MAX_LOG_TAIL_LINES`] log lines.
    Body,
    /// `v` is missing or not 1.
    Version,
    /// `summary` is empty or longer than [`MAX_SUMMARY_CHARS`].
    Summary,
    /// More than [`MAX_ERRORS`] error entries.
    TooManyErrors,
}

/// Validate a report body and return it as JSON, ready for [`scrub`].
pub fn parse(body: &[u8]) -> Result<Value, Invalid> {
    let value: Value = serde_json::from_slice(body).map_err(|_| Invalid::Body)?;
    // The version first: a v2 body would otherwise read as "unknown field".
    match value.get("v").and_then(Value::as_u64) {
        Some(PAYLOAD_VERSION) => {}
        _ if value.is_object() => return Err(Invalid::Version),
        _ => return Err(Invalid::Body),
    }
    let p: Payload = serde_json::from_value(value.clone()).map_err(|_| Invalid::Body)?;
    let summary = p.summary.trim();
    if summary.is_empty() || summary.chars().count() > MAX_SUMMARY_CHARS {
        return Err(Invalid::Summary);
    }
    if p.errors.as_ref().is_some_and(|e| e.len() > MAX_ERRORS) {
        return Err(Invalid::TooManyErrors);
    }
    // `invalid_body`, not a new code: a client that gets 400 on a body with `log_tail` drops the
    // field and retries (§12.4), which is also what it does against a server older than this.
    if p.log_tail
        .as_ref()
        .is_some_and(|l| l.len() > MAX_LOG_TAIL_LINES)
    {
        return Err(Invalid::Body);
    }
    Ok(value)
}

// ---------------------------------------------------------------- fingerprint (§9)

/// `sha256("<code>\n<command>\n<client.version>")` in lowercase hex, from the first error entry
/// (the newest, as the ring lists them), or `None` when the report carries no error. The same
/// failure on the same version gives the same value, so triage can group reports and the client
/// can match its own §9 "already reported" check. Computed on the stored (scrubbed) payload.
pub fn fingerprint(payload: &Value) -> Option<String> {
    let err = payload.get("errors")?.get(0)?;
    let code = err.get("code")?.as_str()?;
    let command = err.get("command")?.as_str()?;
    let version = payload.get("client")?.get("version")?.as_str()?;
    let digest = Sha256::digest(format!("{code}\n{command}\n{version}").as_bytes());
    Some(hex::encode(digest))
}

// ---------------------------------------------------------------- report ids

/// Crockford base32, as ULIDs use it.
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// `rpt_` + a ULID (48-bit unix milliseconds, 80 random bits). Ids sort by time, which is what
/// triage's `after=<id>` paging needs. `last` is the previous id as a number: when the clock
/// has not moved past it (same millisecond, or a clock step back), the id is `last + 1`, so ids
/// from one process never go backwards.
pub fn next_id(last: &mut u128, now_ms: i64) -> String {
    let mut rand = [0u8; 10];
    getrandom::fill(&mut rand).expect("OS RNG");
    let rand = rand
        .iter()
        .fold(0u128, |acc, b| (acc << 8) | u128::from(*b));
    let ts = (now_ms.max(0) as u128) & ((1u128 << 48) - 1);
    let mut id = (ts << 80) | rand;
    if id <= *last {
        id = last.saturating_add(1);
    }
    *last = id;
    let mut out = [0u8; 26];
    for slot in out.iter_mut().rev() {
        *slot = CROCKFORD[(id & 31) as usize];
        id >>= 5;
    }
    format!("rpt_{}", std::str::from_utf8(&out).expect("ascii"))
}

/// Whether `s` has the shape [`next_id`] produces.
pub fn is_report_id(s: &str) -> bool {
    s.strip_prefix("rpt_").is_some_and(|ulid| {
        ulid.len() == 26
            && ulid.as_bytes()[0] <= b'7' // 26 chars carry 130 bits; a ULID uses 128
            && ulid.bytes().all(|b| CROCKFORD.contains(&b))
    })
}

// ---------------------------------------------------------------- scrub (§4)

/// Redaction counts by kind.
pub type Hits = BTreeMap<&'static str, u64>;

/// One pattern. The match is replaced by `pre` + the marker + `post` (the named groups, when the
/// pattern has them); `val` (or the whole match minus `pre`/`post`) is the secret. A match whose
/// value already is a marker, or that `accept` refuses, is left alone and not counted.
struct Rule {
    kind: &'static str,
    re: Regex,
    accept: fn(&str) -> bool,
    marker: Option<&'static str>,
}

fn any(_: &str) -> bool {
    true
}

/// Real API tokens are random: at least 16 characters after the prefix, and a digit or an
/// uppercase letter among them. Plain snake_case words such as `re_try_failed_delivery` (a
/// stable error code) are not tokens.
fn looks_random(token: &str) -> bool {
    let tail = TOKEN_PREFIXES
        .iter()
        .find_map(|p| token.strip_prefix(p))
        .unwrap_or(token);
    tail.len() >= 16
        && tail
            .bytes()
            .any(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
}

/// A bearer value after the word `Bearer` (not after an `Authorization:` header, where any
/// value is redacted): a digit rules out prose like "bearer authentication".
fn looks_like_bearer(value: &str) -> bool {
    value.len() >= 16 && value.bytes().any(|b| b.is_ascii_digit())
}

/// Longest first, so `sk-ant-` is stripped before `sk-` in [`looks_random`].
const TOKEN_PREFIXES: [&str; 13] = [
    "github_pat_",
    "sk-ant-",
    "whsec_",
    "xoxa-",
    "xoxb-",
    "xoxp-",
    "xoxo-",
    "xoxs-",
    "xoxr-",
    "ghp_",
    "gho_",
    "sk-",
    "re_",
];

/// bech32 data characters (no `1`, `b`, `i`, `o`), any case.
const BECH32: &str = "[02-9ac-hj-np-zAC-HJ-NP-Z]";

static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    let rule = |kind, pattern: &str, accept: fn(&str) -> bool| Rule {
        kind,
        re: Regex::new(pattern).expect("static pattern"),
        accept,
        marker: None,
    };
    vec![
        rule("nsec", &format!(r"(?i)\bnsec1{BECH32}{{6,}}"), any),
        rule(
            "ncryptsec",
            &format!(r"(?i)\bncryptsec1{BECH32}{{6,}}"),
            any,
        ),
        rule("cashu_token", r"\bcashu[AB][A-Za-z0-9_\-+/=]{10,}", any),
        // BOLT11: ln + network + optional amount + `1` + data.
        rule(
            "bolt11",
            &format!(r"(?i)\bln(?:bcrt|bc|tbs|tb|sb)[0-9]*[munp]?1{BECH32}{{20,}}"),
            any,
        ),
        // BOLT12 offers, invoice requests and invoices.
        rule("bolt12", &format!(r"(?i)\bln[oir]1{BECH32}{{20,}}"), any),
        // A header value is a credential whatever it looks like (`Bearer`, `Basic`, `Nostr`).
        rule(
            "bearer",
            r#"(?i)(?P<pre>\bauthorization"?\s*[:=]\s*"?)(?P<val>(?:(?:bearer|basic|nostr|token)\s+)?[^\s"',;]+)"#,
            any,
        ),
        rule(
            "bearer",
            r"(?i)(?P<pre>\bbearer\s+)(?P<val>[A-Za-z0-9._~+/=\-]{16,})",
            looks_like_bearer,
        ),
        rule(
            "token",
            r"\b(?:github_pat_|sk-ant-|sk-|ghp_|gho_|re_|whsec_|xox[aboprs]-)[A-Za-z0-9_\-+/=]{16,}",
            looks_random,
        ),
        // `scheme://user:pass@host` -> `scheme://[redacted:url_secret]@host`.
        rule(
            "url_secret",
            r"(?i)(?P<pre>\b[a-z][a-z0-9+.\-]*://)(?P<val>[^/\s@:?#]+(?::[^/\s@?#]*)?)(?P<post>@)",
            any,
        ),
        // `?token=…`, `&api_key=…`, `&sig=…`: the name is kept, the value goes.
        rule(
            "url_secret",
            r#"(?i)(?P<pre>[?&](?:[a-z0-9]+[_\-])*(?:token|key|secret|sig|password)=)(?P<val>[^&#\s"'<>]+)"#,
            any,
        ),
        rule(
            "email",
            r"\b[A-Za-z0-9._%+\-]+@[A-Za-z0-9](?:[A-Za-z0-9\-]*[A-Za-z0-9])?(?:\.[A-Za-z0-9](?:[A-Za-z0-9\-]*[A-Za-z0-9])?)*\.[A-Za-z]{2,}\b",
            any,
        ),
        // `/home/<name>` and `/Users/<name>` become `~` (§4 "Paths"). Not inside a URL path
        // (`https://x.example/home/a` has a letter before the slash).
        Rule {
            marker: Some("~"),
            ..rule(
                "path",
                r"(?P<pre>^|[^A-Za-z0-9._\-~])(?P<val>/(?:home|Users)/[^/\s\x22'\\:;,)\]}]+)",
                any,
            )
        },
    ]
});

const MARKER_PREFIX: &str = "[redacted:";

/// Scrub one string; `None` when nothing was replaced.
pub fn scrub_str(s: &str, hits: &mut Hits) -> Option<String> {
    let mut out: Option<String> = None;
    for rule in RULES.iter() {
        let current = out.as_deref().unwrap_or(s);
        let mut n = 0u64;
        let replaced = rule.re.replace_all(current, |c: &Captures| {
            let whole = c.get(0).expect("match").as_str();
            let pre = c.name("pre").map_or("", |m| m.as_str());
            let post = c.name("post").map_or("", |m| m.as_str());
            let val = c
                .name("val")
                .map_or(&whole[pre.len()..whole.len() - post.len()], |m| m.as_str());
            if val.starts_with(MARKER_PREFIX) || !(rule.accept)(val) {
                return whole.to_string();
            }
            n += 1;
            match rule.marker {
                Some(m) => format!("{pre}{m}{post}"),
                None => format!("{pre}{MARKER_PREFIX}{}]{post}", rule.kind),
            }
        });
        if n > 0 {
            *hits.entry(rule.kind).or_default() += n;
            out = Some(replaced.into_owned());
        }
    }
    out
}

/// Scrub every string value in `payload` (object keys are left alone) and return what was
/// replaced, by kind.
pub fn scrub(payload: &mut Value) -> Hits {
    let mut hits = Hits::new();
    scrub_value(payload, &mut hits);
    hits
}

fn scrub_value(v: &mut Value, hits: &mut Hits) {
    match v {
        Value::String(s) => {
            if let Some(clean) = scrub_str(s, hits) {
                *s = clean;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|i| scrub_value(i, hits)),
        Value::Object(map) => map.values_mut().for_each(|i| scrub_value(i, hits)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEX64: &str = "5fda3774ed565fd500ae7e4289f839a0f06dc2aee4cc19a1acf783b77bfe73ec";

    fn scrubbed(s: &str) -> (String, Hits) {
        let mut hits = Hits::new();
        let out = scrub_str(s, &mut hits).unwrap_or_else(|| s.to_string());
        (out, hits)
    }

    fn one(s: &str, kind: &str) -> String {
        let (out, hits) = scrubbed(s);
        assert_eq!(
            hits.iter().map(|(k, n)| (*k, *n)).collect::<Vec<_>>(),
            vec![(kind, 1)],
            "{s:?} -> {out:?}"
        );
        // A second pass finds nothing: markers are never re-counted.
        assert_eq!(scrubbed(&out), (out.clone(), Hits::new()), "{out:?}");
        out
    }

    #[test]
    fn each_pattern_is_redacted() {
        let nsec = "nsec1vl029mgpspedva04g90vltkh6fvh240zqtv9k0t9af8935ke9laqsnlfe5";
        assert_eq!(
            one(&format!("key {nsec} leaked"), "nsec"),
            "key [redacted:nsec] leaked"
        );
        assert_eq!(one(&nsec.to_uppercase(), "nsec"), "[redacted:nsec]");
        assert_eq!(
            one(
                "ncryptsec1qgg9947rlpvqu76pj5ecreduf9jxhselq2nae2kghhvd5g7dgjtcxfqtd67p9m0w57lspw8gsq6yphnm8623nsl8xn9j4jdzz84zm3frztj3z7s35vpzmqf6ksu8r89qk5z2zxfmu5gv8th8wclt0h4p",
                "ncryptsec"
            ),
            "[redacted:ncryptsec]"
        );
        assert_eq!(
            one(
                "token cashuAeyJ0b2tlbiI6W3sibWludCI6Imh0dHBzOi8v end",
                "cashu_token"
            ),
            "token [redacted:cashu_token] end"
        );
        assert_eq!(
            one(
                "cashuBo2FteCJodHRwczovL25vZmVlcy50ZXN0bnV0LmNhc2h1LnNw",
                "cashu_token"
            ),
            "[redacted:cashu_token]"
        );
        assert_eq!(
            one(
                "pay lnbc2500u1pvjluezsp5zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygspp5qqqsyqcyq5rqwzqfqqqsyqcyq5rqwzqfqqqsyqcyq5rqwzqfqypqdq5xysxxatsyp3k7enxv4jsxqzpu9qrsgquk0rl77nj30yxdy8j9vdx85fkpmdla2087ne0xh8nhedh8w27kyke0lp53ut353s06fv3qfegext0eh0ymjpf39tuven09sam30g4vgpfna3rh",
                "bolt11"
            ),
            "pay [redacted:bolt11]"
        );
        assert_eq!(
            one(
                "LNBC1PVJLUEZPP5QQQSYQCYQ5RQWZQFQQQSYQCYQ5RQWZQFQQQSYQCYQ5RQWZQFQYPQ",
                "bolt11"
            ),
            "[redacted:bolt11]"
        );
        assert_eq!(
            one(
                "offer lno1qgsqvgnwgcg35z6ee2h3yczraddm72xrfua9uve2rlrm9deu7xyfzrc",
                "bolt12"
            ),
            "offer [redacted:bolt12]"
        );
        assert_eq!(
            one("Authorization: Bearer abc.def", "bearer"),
            "Authorization: [redacted:bearer]"
        );
        assert_eq!(
            one(r#"{"authorization": "Nostr eyJpZCI6IjEy"}"#, "bearer"),
            r#"{"authorization": "[redacted:bearer]"}"#
        );
        assert_eq!(
            one("curl -H 'x: y' bearer eyJhbGciOiJIUzI1NiJ9.e30.x", "bearer"),
            "curl -H 'x: y' bearer [redacted:bearer]"
        );
        for token in [
            "sk-ant-api03-AbCdEf0123456789xyzXYZ",
            "sk-proj-AbCdEf0123456789xyz",
            "ghp_16C7e42F292c6912E7710c838347Ae178B4a",
            "gho_16C7e42F292c6912E7710c838347Ae178B4a",
            "github_pat_11ABCDEFG0123456789_abcdefghijk",
            "re_123abc456DEF789ghi",
            "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
            "xoxb-123456789012-abcdefABCDEF",
        ] {
            assert_eq!(
                one(&format!("key={token};"), "token"),
                "key=[redacted:token];",
                "{token}"
            );
        }
        assert_eq!(
            one(
                "https://alice:hunter2@git.example.com/repo.git",
                "url_secret"
            ),
            "https://[redacted:url_secret]@git.example.com/repo.git"
        );
        assert_eq!(
            one(
                "https://api.example.com/v1?user=1&api_key=abc123&x=2",
                "url_secret"
            ),
            "https://api.example.com/v1?user=1&api_key=[redacted:url_secret]&x=2"
        );
        for name in ["token", "key", "secret", "sig", "password", "access_token"] {
            assert_eq!(
                one(&format!("https://h.example/p?{name}=v4lue"), "url_secret"),
                format!("https://h.example/p?{name}=[redacted:url_secret]")
            );
        }
        assert_eq!(
            one("mail me at Jo.Doe+tag@mail.example.co.uk please", "email"),
            "mail me at [redacted:email] please"
        );
        assert_eq!(
            one("open /home/alice/.maxplayer/config.toml", "path"),
            "open ~/.maxplayer/config.toml"
        );
        assert_eq!(one("\"/Users/bob/work\"", "path"), "\"~/work\"");
        assert_eq!(one("/home/carol", "path"), "~");
    }

    #[test]
    fn what_triage_needs_is_kept() {
        for keep in [
            HEX64,
            &format!("event {HEX64} by {HEX64}"),
            "price 2100 sats, paid 2,100 sat",
            "wss://relay.maxplayer.ai",
            "https://mint.minibits.cash/Bitcoin",
            "https://mint.example/v1/keysets?unit=sat",
            "https://www.maxplayer.ai/home/docs",
            "npub180cvv07tjdrrgpa0j7j7tmnyl2yr6yr7l8j4s3evf6u64th6gkwsyjh6w6",
            "relay_timeout in award_claim",
            "re_try_failed_delivery",
            "a task-manager-for-small-skills thing",
            "bearer authentication failed",
            "cashu wallet",
            "the home directory",
            "/home/",
            "user@localhost",
            "",
        ] {
            assert_eq!(scrubbed(keep), (keep.to_string(), Hits::new()), "{keep:?}");
        }
    }

    #[test]
    fn counts_add_up_over_a_nested_payload() {
        let mut p = json!({
            "v": 1,
            "summary": "failed for a@b.example with nsec1vl029mgpspedva04g90vltkh6fvh240zqtv9k0t9af8935ke9laqsnlfe5",
            "client": { "version": "0.8.6" },
            "job": { "id": HEX64, "content": { "prompt": ["see /home/dave/x", "c@d.example"] } },
            "errors": [{ "id": "err_1", "at": 1, "command": "collect", "code": "x", "message": "e@f.example" }],
            "redactions": { "email": 2 }
        });
        let hits = scrub(&mut p);
        assert_eq!(hits, Hits::from([("email", 3), ("nsec", 1), ("path", 1)]));
        assert_eq!(p["job"]["content"]["prompt"][0], "see ~/x");
        assert_eq!(p["job"]["id"], HEX64);
        assert_eq!(p["redactions"]["email"], 2);
        assert_eq!(
            p["summary"],
            "failed for [redacted:email] with [redacted:nsec]"
        );
        assert!(scrub(&mut p).is_empty(), "idempotent");
    }

    fn minimal() -> Value {
        json!({ "v": 1, "summary": "it broke", "client": { "version": "0.8.6" } })
    }

    fn parse_json(v: &Value) -> Result<Value, Invalid> {
        parse(v.to_string().as_bytes())
    }

    #[test]
    fn the_spec_example_parses() {
        let full = json!({
            "v": 1,
            "summary": "award_claim hangs after the seller delivered",
            "client": { "version": "0.8.6", "commit": "4602ed15", "os": "linux", "arch": "x86_64",
                        "install": "npm", "surface": "cli", "mcp_client": "claude-code/2.1" },
            "home": { "role": "buyer", "relay": "wss://relay.maxplayer.ai",
                      "mint": "https://mint.example", "nix": true, "daemon_running": true },
            "doctor": [ { "check": "relay", "ok": true, "detail": "…" },
                        { "check": "mint", "ok": false, "detail": "x", "status": "warn", "hint": "y" } ],
            "job": { "id": "abc", "event_ids": [HEX64], "state": "awarded", "review": "pending",
                     "seller": HEX64, "price_sats": 100, "content": null },
            "errors": [ { "id": "err_1", "at": 1797577200_i64, "command": "award_claim",
                          "code": "relay_timeout", "message": "…" } ],
            "redactions": { "nsec": 0, "cashu_token": 1, "bearer": 0, "email": 1, "path": 4 }
        });
        assert_eq!(parse_json(&full).unwrap(), full);
        assert_eq!(parse_json(&minimal()).unwrap(), minimal());
    }

    #[test]
    fn bad_payloads_are_refused() {
        let with = |f: &dyn Fn(&mut Value)| {
            let mut v = minimal();
            f(&mut v);
            parse_json(&v)
        };
        assert_eq!(parse(b"not json"), Err(Invalid::Body));
        assert_eq!(parse(b"[1]"), Err(Invalid::Body));
        assert_eq!(with(&|v| v["v"] = json!(2)), Err(Invalid::Version));
        assert_eq!(with(&|v| v["v"] = json!("1")), Err(Invalid::Version));
        assert_eq!(
            with(&|v| {
                v.as_object_mut().unwrap().remove("v");
            }),
            Err(Invalid::Version)
        );
        // `log_tail` is a list of strings, never a blob or anything else.
        assert_eq!(with(&|v| v["log_tail"] = json!("x")), Err(Invalid::Body));
        assert_eq!(
            with(&|v| v["log_tail"] = json!(["a", 1])),
            Err(Invalid::Body)
        );
        assert_eq!(
            with(&|v| v["log_tail"] = json!([{ "line": "a" }])),
            Err(Invalid::Body)
        );
        assert_eq!(
            with(&|v| v["client"]["env"] = json!({})),
            Err(Invalid::Body)
        );
        assert_eq!(
            with(&|v| v["home"] = json!({ "wallet_seed": "x" })),
            Err(Invalid::Body)
        );
        assert_eq!(
            with(&|v| v["job"] = json!({ "id": "a", "secret": 1 })),
            Err(Invalid::Body)
        );
        assert_eq!(
            with(&|v| v["doctor"] = json!([{ "check": "a", "ok": true, "x": 1 }])),
            Err(Invalid::Body)
        );
        assert_eq!(
            with(&|v| {
                v["errors"] =
                    json!([{ "id": "e", "at": 1, "command": "c", "code": "x", "stack": "" }])
            }),
            Err(Invalid::Body)
        );
        assert_eq!(
            with(&|v| {
                v["client"].as_object_mut().unwrap().remove("version");
            }),
            Err(Invalid::Body)
        );
        assert_eq!(
            with(&|v| {
                v.as_object_mut().unwrap().remove("summary");
            }),
            Err(Invalid::Body)
        );
        assert_eq!(
            with(&|v| v["summary"] = json!("  \n ")),
            Err(Invalid::Summary)
        );
        assert_eq!(
            with(&|v| v["summary"] = json!("é".repeat(MAX_SUMMARY_CHARS + 1))),
            Err(Invalid::Summary)
        );
        assert!(with(&|v| v["summary"] = json!("é".repeat(MAX_SUMMARY_CHARS))).is_ok());
        let err = json!({ "id": "e", "at": 1, "command": "c", "code": "x", "message": "m" });
        assert_eq!(
            with(&|v| v["errors"] = json!(vec![err.clone(); MAX_ERRORS + 1])),
            Err(Invalid::TooManyErrors)
        );
        assert!(with(&|v| v["errors"] = json!(vec![err.clone(); MAX_ERRORS])).is_ok());
    }

    #[test]
    fn kind_is_bug_or_feedback_or_absent() {
        for kind in [json!("bug"), json!("feedback"), Value::Null] {
            let mut v = minimal();
            v["kind"] = kind;
            assert_eq!(parse_json(&v), Ok(v.clone()));
        }
        for kind in [json!("idea"), json!("Feedback"), json!(""), json!(1)] {
            let mut v = minimal();
            v["kind"] = kind;
            assert_eq!(parse_json(&v), Err(Invalid::Body), "{v}");
        }
    }

    /// An automatic report from a seller daemon (§12.3).
    fn daemon_report(lines: usize) -> Value {
        let mut v = minimal();
        v["summary"] = json!("seller daemon: execution_failed on job j1");
        v["client"]["surface"] = json!("daemon");
        v["job"] = json!({ "id": "j1", "state": "failed", "price_sats": 100, "content": null });
        v["errors"] = json!([{ "id": "err_1", "at": 1, "command": "serve",
                               "code": "execution_failed" }]);
        v["log_tail"] = json!(
            (0..lines)
                .map(|i| format!("seller node: job j1 step {i}"))
                .collect::<Vec<_>>()
        );
        v
    }

    #[test]
    fn a_log_tail_and_the_daemon_surface_are_accepted_within_limits() {
        for n in [0, 1, MAX_LOG_TAIL_LINES] {
            let v = daemon_report(n);
            assert_eq!(parse_json(&v), Ok(v.clone()), "{n} lines");
        }
        let mut v = minimal();
        v["client"]["surface"] = json!("daemon");
        assert_eq!(parse_json(&v), Ok(v.clone()));
        // `null` reads as absent, the same as every other optional field.
        let mut v = minimal();
        v["log_tail"] = Value::Null;
        assert_eq!(parse_json(&v), Ok(v.clone()));
    }

    #[test]
    fn more_than_200_log_lines_are_refused() {
        assert_eq!(
            parse_json(&daemon_report(MAX_LOG_TAIL_LINES + 1)),
            Err(Invalid::Body)
        );
        assert_eq!(
            parse_json(&daemon_report(10 * MAX_LOG_TAIL_LINES)),
            Err(Invalid::Body)
        );
    }

    #[test]
    fn every_log_line_is_scrubbed_and_counted() {
        let mut p = daemon_report(2);
        p["log_tail"] = json!([
            "seller node: job j1 started in /home/bob/seat",
            "seller node WARN: feedback publish failed: Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123456789",
            format!("seller node: paid by {HEX64} 100 sats via https://mint.minibits.cash/Bitcoin"),
            "seller node: token cashuBo2FteCJodHRwczovL21pbnQuZXhhbXBsZS5jb20 from c@d.example",
        ]);
        let hits = scrub(&mut p);
        assert_eq!(
            hits,
            Hits::from([("bearer", 1), ("cashu_token", 1), ("email", 1), ("path", 1)])
        );
        assert_eq!(
            p["log_tail"],
            json!([
                "seller node: job j1 started in ~/seat",
                "seller node WARN: feedback publish failed: Authorization: [redacted:bearer]",
                format!(
                    "seller node: paid by {HEX64} 100 sats via https://mint.minibits.cash/Bitcoin"
                ),
                "seller node: token [redacted:cashu_token] from [redacted:email]",
            ])
        );
        assert!(scrub(&mut p).is_empty(), "idempotent");
    }

    #[test]
    fn fingerprint_is_code_command_version_of_the_first_error() {
        let mut p = minimal();
        assert_eq!(fingerprint(&p), None);
        p["errors"] = json!([]);
        assert_eq!(fingerprint(&p), None);
        p["errors"] = json!([
            { "id": "e2", "at": 2, "command": "award_claim", "code": "relay_timeout", "message": "a" },
            { "id": "e1", "at": 1, "command": "collect", "code": "other", "message": "b" }
        ]);
        let want = hex::encode(Sha256::digest(b"relay_timeout\naward_claim\n0.8.6"));
        assert_eq!(fingerprint(&p).as_deref(), Some(want.as_str()));
        // The message and the error id do not matter; the version does.
        p["errors"][0]["message"] = json!("different");
        p["errors"][0]["id"] = json!("e9");
        assert_eq!(fingerprint(&p).as_deref(), Some(want.as_str()));
        p["client"]["version"] = json!("0.8.7");
        assert_ne!(fingerprint(&p).as_deref(), Some(want.as_str()));
    }

    #[test]
    fn ids_are_ulids_that_never_go_backwards() {
        let mut last = 0u128;
        let t = 1_797_577_200_000_i64;
        let a = next_id(&mut last, t);
        assert!(is_report_id(&a), "{a}");
        assert_eq!(a.len(), 30);
        // Same millisecond, then a clock step back: still increasing.
        let b = next_id(&mut last, t);
        let c = next_id(&mut last, t - 5_000);
        let d = next_id(&mut last, t + 1);
        assert!(a < b && b < c && c < d, "{a} {b} {c} {d}");
        // The time part is the first 10 characters.
        let mut fresh = 0u128;
        let later = next_id(&mut fresh, t + 86_400_000);
        assert!(later[..14] > a[..14]);
        for bad in [
            "",
            "rpt_",
            "rpt_01ARZ3NDEKTSV4RRFFQ69G5FA",
            "rpt_01ARZ3NDEKTSV4RRFFQ69G5FAVX",
            "rpt_01arz3ndektsv4rrffq69g5fav",
            "rpt_01ARZ3NDEKTSV4RRFFQ69G5FAU",
            "rpt_81ARZ3NDEKTSV4RRFFQ69G5FAV",
            "err_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        ] {
            assert!(!is_report_id(bad), "{bad}");
        }
        assert!(is_report_id("rpt_01ARZ3NDEKTSV4RRFFQ69G5FAV"));
    }
}
