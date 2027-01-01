//! The local error ring and the "you can offer a report" hint (docs/specs/maxplayer-report.md §9).
//!
//! `<home>/errors.jsonl` keeps the last [`RING_CAP`] unexpected errors, one JSON object per line,
//! each with an `err_…` id, the time, the command or MCP tool, a stable code and the redacted
//! message. `maxplayer report --error <id>` (MCP `report` with `error_id`) files one of them.
//!
//! # What is recorded
//!
//! Only errors that may be maxplayer's fault. The rule is deliberately conservative, because a
//! hint on a user error teaches agents to ignore hints:
//!
//! - **CLI:** a command that exits with the runtime-error code (2). Usage errors (exit 1) never
//!   reach the ring, and neither do the long-running daemons (`serve`, `watch`, `mcp`), whose exit
//!   is an operator's stop more often than a failure, nor `doctor` (a FAIL row is a finding about
//!   the box), nor `report` itself.
//! - **MCP:** a tool call that ended in an error result, except the `report` tool.
//! - **Seller daemon:** only with `[reports] send_on_error` on, each automatic-report trigger
//!   (spec §12.2) as `command = "serve"` with its own code ([`record_coded`]).
//! - **Both:** a message that reads as a user error ([`is_user_error`]) is skipped: bad or missing
//!   arguments, an unknown or moved tool, an unfunded wallet or a spend over the budget, and an
//!   unlinked key (anything the relay-refusal hint would tell the user to fix with
//!   `maxplayer account link`).
//!
//! # Hints, without nagging
//!
//! A recorded error gets one hint line (MCP: after the debugging-guide line; CLI: on stderr) unless
//! `reports.auto = "never"`, its fingerprint (hash of code, command and version) was already
//! reported, it was already offered in the last 7 days, or this home already showed 2 hints in the
//! last 24 hours. That bookkeeping lives in `<home>/report-hints.json`; reported fingerprints are
//! kept 180 days, like the reports themselves.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use maxplayer_core::home::ReportsAuto;
use serde::{Deserialize, Serialize};

use super::redact::{Counts, Redactor};

pub const RING_FILE: &str = "errors.jsonl";
pub const HINTS_FILE: &str = "report-hints.json";
/// The ring keeps this many entries (spec §9).
pub const RING_CAP: usize = 50;
/// A recorded message is cut to this many characters: the ring is context, not a log.
const MESSAGE_MAX_CHARS: usize = 1000;
/// An error offered once is not offered again for 7 days (spec §9).
pub const OFFER_QUIET_SECS: u64 = 7 * 86_400;
/// At most this many hints per home in any 24 hours (spec §9: 2 per day).
pub const HINTS_PER_DAY: usize = 2;
const DAY_SECS: u64 = 86_400;
/// How long a reported fingerprint is remembered: the service keeps reports 180 days (spec §6).
const REPORTED_KEEP_SECS: u64 = 180 * 86_400;

/// One recorded error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorEntry {
    pub id: String,
    /// Unix seconds.
    pub at: u64,
    /// The CLI command (`wallet send`) or the MCP tool (`award_claim`).
    pub command: String,
    pub code: String,
    /// Redacted when recorded.
    pub message: String,
    /// The maxplayer version that recorded it: part of the fingerprint, so a new release offers a
    /// known error again.
    pub version: String,
    /// What redaction replaced in `message` (non-zero kinds only), so a report counts it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub redactions: BTreeMap<String, u64>,
    /// The job the failed call named. Kept on this machine (a report's `errors[]` has no such
    /// field): it picks the errors that belong to a reported job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

impl ErrorEntry {
    /// Whether this error came from a call about `job_id`, or its message names that job.
    pub fn is_about(&self, job_id: &str) -> bool {
        self.job_id.as_deref() == Some(job_id) || self.message.contains(job_id)
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.code, &self.command, &self.version)
    }

    /// The entry as a report carries it (spec §3 `errors[]`).
    pub fn to_payload(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "at": self.at,
            "command": self.command,
            "code": self.code,
            "message": self.message,
        })
    }
}

/// Where the error came from: decides the wording of the hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Cli,
    Mcp,
    /// The seller daemon's automatic reports (spec §12). Never hinted: it reports on its own.
    Daemon,
}

/// `hash(code, command, version)` (spec §9): `sha256("<code>\n<command>\n<version>")` in lowercase
/// hex, the same value the registration service stores as a report's `fingerprint` (computed there
/// from the first error and `client.version`), so "already reported" means the same thing on both
/// sides.
pub fn fingerprint(code: &str, command: &str, version: &str) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(
        format!("{code}\n{command}\n{version}").as_bytes(),
    ))
}

/// A stable, readable code for a message that carries none: the first words of its first clause,
/// lowercased and joined with `_` (`tool deadline exceeded (15s) for get_job` →
/// `tool_deadline_exceeded`). Words with digits are dropped, so ids, amounts and durations do not
/// split one error into many fingerprints.
pub fn code_for(message: &str) -> String {
    let first_line = message.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let clause_end = first_line
        .find([':', ';', '(', '—'])
        .or_else(|| first_line.find(". "))
        .unwrap_or(first_line.len());
    let words: Vec<String> = first_line[..clause_end]
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .filter(|w| !w.is_empty() && !w.chars().any(|c| c.is_ascii_digit()))
        .map(|w| w.to_ascii_lowercase().replace('-', "_"))
        .take(6)
        .collect();
    let mut code = words.join("_");
    code.truncate(48);
    let code = code.trim_end_matches('_').to_owned();
    if code.is_empty() {
        "error".to_owned()
    } else {
        code
    }
}

/// Messages that mean the user (or the agent's arguments) has something to fix, not maxplayer.
/// Lowercase substrings; see the module docs for the rule.
const USER_ERROR_MARKERS: &[&str] = &[
    // arguments and usage
    "unknown argument",
    "unknown option",
    "unknown tool",
    "unknown command",
    "requires a value",
    "missing value",
    "is required",
    "must be a ",
    "must be an ",
    "must be one of",
    "must be non-empty",
    "arguments must be",
    "params:",
    "usage:",
    "moved to the maxplayer cli",
    "requires the wallet feature",
    "requires rebuilding",
    // money the user has to add or allow
    "insufficient",
    "no balance",
    "not enough",
    "fund your wallet",
    "exceeds the per-job",
    "per_job_budget",
    // the account the user has to link
    "not linked",
    "account link",
    "not_registered",
    "not_linked",
];

/// Whether `message` reads as a user error (never recorded, never hinted).
pub fn is_user_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    if USER_ERROR_MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }
    // The relay refusal of an unregistered key: the same test the "link this key" hint uses.
    maxplayer_core::relay_refusal::is_registration_refusal(message)
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `err_` + 16 hex: unique within one home's 50-entry ring (time, process and a counter).
fn new_error_id(now: u64) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let seed = format!("{now}:{nanos}:{}:{seq}", std::process::id());
    format!("err_{}", &fingerprint(&seed, "", "")[..16])
}

fn is_hex64(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// Every entry, oldest first. A line that does not parse is skipped (a ring is best effort).
pub fn load(root: &Path) -> Vec<ErrorEntry> {
    std::fs::read_to_string(root.join(RING_FILE))
        .map(|text| {
            text.lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Every entry, newest first (`maxplayer report errors`).
pub fn newest_first(root: &Path) -> Vec<ErrorEntry> {
    let mut entries = load(root);
    entries.reverse();
    entries
}

pub fn find(root: &Path, id: &str) -> Option<ErrorEntry> {
    load(root).into_iter().find(|e| e.id == id)
}

/// Write `text` to `path` through a temp file and a rename, owner-only: the ring holds error text
/// from this home, redacted or not.
pub(super) fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

/// Append one error (redacted, cut to [`MESSAGE_MAX_CHARS`]) and keep the newest [`RING_CAP`].
pub fn record(
    root: &Path,
    command: &str,
    message: &str,
    redactor: &Redactor,
    now: u64,
) -> std::io::Result<ErrorEntry> {
    record_with(root, command, None, message, None, redactor, now)
}

/// [`record`] with a stable `code` given by the caller instead of one derived from the message: the
/// seller daemon's trigger codes (spec §12.2).
pub fn record_coded(
    root: &Path,
    command: &str,
    code: &str,
    message: &str,
    redactor: &Redactor,
    now: u64,
) -> std::io::Result<ErrorEntry> {
    record_with(root, command, Some(code), message, None, redactor, now)
}

fn record_with(
    root: &Path,
    command: &str,
    code: Option<&str>,
    message: &str,
    job_id: Option<&str>,
    redactor: &Redactor,
    now: u64,
) -> std::io::Result<ErrorEntry> {
    let mut counts = Counts::default();
    let mut message = redactor.scrub(message.trim(), &mut counts);
    if message.chars().count() > MESSAGE_MAX_CHARS {
        message = message
            .chars()
            .take(MESSAGE_MAX_CHARS - 1)
            .collect::<String>()
            + "…";
    }
    let entry = ErrorEntry {
        id: new_error_id(now),
        at: now,
        command: command.to_owned(),
        code: code
            .map(str::to_owned)
            .unwrap_or_else(|| code_for(&message)),
        message,
        version: maxplayer_core::version().to_owned(),
        redactions: counts.nonzero(),
        job_id: job_id.filter(|id| is_hex64(id)).map(str::to_owned),
    };
    let mut entries = load(root);
    entries.push(entry.clone());
    let skip = entries.len().saturating_sub(RING_CAP);
    let mut text = String::new();
    for e in &entries[skip..] {
        text.push_str(&serde_json::to_string(e).map_err(std::io::Error::other)?);
        text.push('\n');
    }
    write_private(&root.join(RING_FILE), &text)?;
    Ok(entry)
}

/// `<home>/report-hints.json`: which fingerprints were reported or offered, and when hints were
/// shown. Times are unix seconds.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct HintState {
    reported: BTreeMap<String, u64>,
    offered: BTreeMap<String, u64>,
    hints: Vec<u64>,
}

impl HintState {
    fn load(root: &Path) -> Self {
        std::fs::read_to_string(root.join(HINTS_FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn prune(&mut self, now: u64) {
        self.reported
            .retain(|_, at| now.saturating_sub(*at) < REPORTED_KEEP_SECS);
        self.offered
            .retain(|_, at| now.saturating_sub(*at) < OFFER_QUIET_SECS);
        self.hints.retain(|at| now.saturating_sub(*at) < DAY_SECS);
    }

    fn save(&self, root: &Path) -> std::io::Result<()> {
        let text = serde_json::to_string(self).map_err(std::io::Error::other)?;
        write_private(&root.join(HINTS_FILE), &text)
    }
}

/// Decide whether `entry` gets a hint now, and if so remember that it was offered. `false` with
/// `reports.auto = "never"`, for an already reported or recently offered fingerprint, and once the
/// home showed [`HINTS_PER_DAY`] hints in the last 24 hours.
pub fn take_hint(root: &Path, entry: &ErrorEntry, auto: ReportsAuto, now: u64) -> bool {
    if auto == ReportsAuto::Never {
        return false;
    }
    let mut state = HintState::load(root);
    state.prune(now);
    let fp = entry.fingerprint();
    if state.reported.contains_key(&fp)
        || state.offered.contains_key(&fp)
        || state.hints.len() >= HINTS_PER_DAY
    {
        return false;
    }
    state.offered.insert(fp, now);
    state.hints.push(now);
    // A hint that cannot be remembered is not shown: it would be shown again on every error.
    state.save(root).is_ok()
}

/// After a report was sent: its errors' fingerprints get no more hints.
pub fn mark_reported(root: &Path, entries: &[ErrorEntry], now: u64) {
    if entries.is_empty() {
        return;
    }
    let mut state = HintState::load(root);
    state.prune(now);
    for entry in entries {
        state.reported.insert(entry.fingerprint(), now);
    }
    let _ = state.save(root);
}

/// The hint line (spec §9), worded for where the agent will run it.
pub fn hint_line(surface: Surface, id: &str) -> String {
    match surface {
        Surface::Mcp => format!(
            "If this looks like a maxplayer bug, you can offer the user to report it: `report` \
             with error_id {id}"
        ),
        Surface::Cli | Surface::Daemon => format!(
            "If this looks like a maxplayer bug, you can offer the user to report it: `maxplayer \
             report --error {id} \"<what went wrong>\"`"
        ),
    }
}

/// Record an unexpected error from `command` (about `job_id`, when the call named one) in the home at
/// `root` and return the hint line to
/// show, if any. Best effort: a user error, an unwritable ring or a suppressed hint returns `None`
/// and never changes how the original error is reported.
pub fn on_error(
    root: &Path,
    auto: ReportsAuto,
    surface: Surface,
    command: &str,
    message: &str,
    job_id: Option<&str>,
) -> Option<String> {
    on_error_at(root, auto, surface, command, message, job_id, now_unix())
}

pub fn on_error_at(
    root: &Path,
    auto: ReportsAuto,
    surface: Surface,
    command: &str,
    message: &str,
    job_id: Option<&str>,
    now: u64,
) -> Option<String> {
    if message.trim().is_empty() || is_user_error(message) {
        return None;
    }
    let redactor = Redactor::for_this_user();
    let entry = record_with(root, command, None, message, job_id, &redactor, now).ok()?;
    take_hint(root, &entry, auto, now).then(|| hint_line(surface, &entry.id))
}

/// Top-level commands whose runtime failures are recorded (see the module docs).
const RECORDED_COMMANDS: &[&str] = &[
    "buyer", "seller", "accept", "collect", "delivery", "review", "wallet", "profile", "whoami",
    "account", "mint", "swarm", "team", "webhook",
];
/// Subcommands that run until stopped: their exit is not an error to offer.
const LONG_RUNNING: &[&str] = &["serve", "watch"];

/// The command name a CLI failure is recorded under (`wallet send`, `collect`), or `None` when this
/// command is not recorded. The second word is kept only when it is a subcommand name, never an id
/// or a value.
pub fn cli_command(args: &[String]) -> Option<String> {
    let top = args.get(1)?;
    if !RECORDED_COMMANDS.contains(&top.as_str()) {
        return None;
    }
    let sub = args.get(2).filter(|s| {
        (1..=24).contains(&s.len())
            && s.starts_with(|c: char| c.is_ascii_lowercase())
            && s.chars().all(|c| c.is_ascii_lowercase() || c == '-')
    });
    // A bare `buyer`/`seller` is the deprecated verbless daemon start.
    if matches!(top.as_str(), "buyer" | "seller") && sub.is_none() {
        return None;
    }
    match sub {
        Some(sub) if LONG_RUNNING.contains(&sub.as_str()) => None,
        Some(sub) => Some(format!("{top} {sub}")),
        None => Some(top.clone()),
    }
}

/// The job a failed command was about: the first 64-hex argument, only for the commands whose hex
/// arguments are job, claim or delivery ids. Never for one that could take a key.
fn cli_job_id(args: &[String]) -> Option<&str> {
    matches!(
        args.get(1)?.as_str(),
        "accept" | "collect" | "delivery" | "review"
    )
    .then(|| args[2..].iter().find(|a| is_hex64(a)))
    .flatten()
    .map(String::as_str)
}

/// The home a CLI command ran against: its `--home <dir>`, else `MAXPLAYER_HOME` or the default.
fn cli_home(args: &[String]) -> Option<std::path::PathBuf> {
    match args.iter().position(|a| a == "--home") {
        Some(i) => args.get(i + 1).map(std::path::PathBuf::from),
        None => maxplayer_core::home::default_home_dir().ok(),
    }
}

/// After a CLI command exited with the runtime-error code: record `last_line` (its last stderr
/// line) and print the hint on `err` when one is due. Only an initialized home with a readable
/// config is written to; nothing is created.
pub fn after_cli_failure(args: &[String], last_line: &str, err: &mut dyn Write) {
    let Some(command) = cli_command(args) else {
        return;
    };
    let Some(root) = cli_home(args) else {
        return;
    };
    if !maxplayer_core::home::is_initialized(&root) {
        return;
    }
    let Ok(config) = maxplayer_core::home::resolve_config_read_only(&root) else {
        return;
    };
    if let Some(hint) = on_error(
        &root,
        config.reports.auto,
        Surface::Cli,
        &command,
        last_line,
        cli_job_id(args),
    ) {
        let _ = writeln!(err, "{hint}");
    }
}

/// Passes stderr through and keeps its last line, so a failed command's message can be recorded
/// without every command returning it.
pub struct StderrTee<'a> {
    inner: &'a mut dyn Write,
    tail: Vec<u8>,
}

/// How much of the end of stderr is kept: enough for any one error line.
const TAIL_BYTES: usize = 8 * 1024;

impl<'a> StderrTee<'a> {
    pub fn new(inner: &'a mut dyn Write) -> Self {
        Self {
            inner,
            tail: Vec::new(),
        }
    }

    /// The writer back, and the last non-empty line written through it.
    pub fn into_parts(self) -> (&'a mut dyn Write, String) {
        let text = String::from_utf8_lossy(&self.tail);
        let last = text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .to_owned();
        (self.inner, last)
    }
}

impl Write for StderrTee<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.tail.extend_from_slice(&buf[..n]);
        if self.tail.len() > TAIL_BYTES {
            let cut = self.tail.len() - TAIL_BYTES;
            self.tail.drain(..cut);
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    pub(crate) fn temp_root(label: &str) -> std::path::PathBuf {
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "maxplayer-report-ring-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn the_ring_keeps_the_newest_fifty_with_err_ids() {
        let root = temp_root("trim");
        for i in 0..(RING_CAP + 7) {
            record(
                &root,
                "get_job",
                &format!("relay timed out after {i}s"),
                &Redactor::default(),
                1_000 + i as u64,
            )
            .unwrap();
        }
        let entries = load(&root);
        assert_eq!(entries.len(), RING_CAP);
        assert_eq!(entries[0].at, 1_007, "the oldest seven were dropped");
        assert_eq!(entries.last().unwrap().at, 1_000 + RING_CAP as u64 + 6);
        let ids: std::collections::BTreeSet<_> = entries.iter().map(|e| e.id.clone()).collect();
        assert_eq!(ids.len(), RING_CAP, "ids are unique");
        assert!(
            entries
                .iter()
                .all(|e| e.id.starts_with("err_") && e.id.len() == 20)
        );
        // Digits are not part of the code, so every entry shares one fingerprint.
        assert!(entries.iter().all(|e| e.code == "relay_timed_out_after"));
        assert_eq!(newest_first(&root)[0].at, 1_000 + RING_CAP as u64 + 6);
        let last = entries.last().unwrap();
        assert_eq!(find(&root, &last.id).as_ref(), Some(last));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(root.join(RING_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn recorded_messages_are_redacted_cut_and_counted() {
        let root = temp_root("redact");
        let long = "x".repeat(MESSAGE_MAX_CHARS + 50);
        let entry = record(
            &root,
            "wallet send",
            &format!("send failed for ops@example.com: {long}"),
            &Redactor::default(),
            5,
        )
        .unwrap();
        assert!(
            entry
                .message
                .starts_with("send failed for [redacted:email]: ")
        );
        assert!(entry.message.ends_with('…'));
        assert_eq!(entry.message.chars().count(), MESSAGE_MAX_CHARS);
        assert_eq!(entry.redactions.get("email"), Some(&1));
        assert_eq!(entry.code, "send_failed_for_redacted");
        let payload = entry.to_payload();
        let mut keys: Vec<_> = payload.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, vec!["at", "code", "command", "id", "message"]);
    }

    #[test]
    fn codes_are_stable_and_readable() {
        assert_eq!(
            code_for("tool deadline exceeded (15s) for get_job; server still alive"),
            "tool_deadline_exceeded"
        );
        assert_eq!(
            code_for("Could not reach the registration service at https://x (timed out)."),
            "could_not_reach_the_registration_service"
        );
        assert_eq!(
            code_for("buyer daemon did not come up on /h/buyer.sock within 10s"),
            "buyer_daemon_did_not_come_up"
        );
        assert_eq!(code_for(""), "error");
        assert_eq!(code_for("12345"), "error");
        // The registration service's own vector (maxplayer-registration report.rs, a2d50cdf).
        assert_eq!(
            fingerprint("relay_timeout", "award_claim", "0.8.6"),
            "bbb8209d7050e0da96a5b794dec11c9985a7b25e2b26b5dc49ad8ccb95c99577"
        );
        assert_ne!(fingerprint("a", "b", "1"), fingerprint("a", "b", "2"));
        assert_ne!(fingerprint("ab", "", "1"), fingerprint("a", "b", "1"));
    }

    #[test]
    fn user_errors_are_not_recorded() {
        let root = temp_root("user");
        for message in [
            "wallet_pending: unknown argument foo",
            "unknown tool: frobnicate (MCP surface is post_job, …)",
            "get_job params: missing field `job_id`",
            "no balance at any accepted mint — post_job prerequisite: fund your wallet",
            "Insufficient funds: need 100 sats",
            "This key is not linked to an email yet. Run `maxplayer account link` first.",
            "NIP-42 sign-in refused: restricted: not a relay member",
            "",
        ] {
            assert_eq!(
                on_error_at(
                    &root,
                    ReportsAuto::Ask,
                    Surface::Mcp,
                    "post_job",
                    message,
                    None,
                    10
                ),
                None,
                "{message}"
            );
        }
        assert!(load(&root).is_empty());
    }

    /// §9 no-nagging: one hint per fingerprint per 7 days, none once reported, at most two per
    /// day, none with `never`.
    #[test]
    fn hints_are_suppressed_by_fingerprint_daily_cap_and_never() {
        let root = temp_root("hints");
        let t0 = 2_000_000;
        let first = on_error_at(
            &root,
            ReportsAuto::Ask,
            Surface::Mcp,
            "award_claim",
            "relay closed the socket",
            None,
            t0,
        );
        let hint = first.expect("first error is offered");
        let id = &load(&root)[0].id;
        assert_eq!(
            hint,
            format!(
                "If this looks like a maxplayer bug, you can offer the user to report it: `report` with error_id {id}"
            )
        );
        // Same fingerprint again within 7 days: recorded, not offered.
        assert_eq!(
            on_error_at(
                &root,
                ReportsAuto::Ask,
                Surface::Mcp,
                "award_claim",
                "relay closed the socket",
                None,
                t0 + 60
            ),
            None
        );
        assert_eq!(load(&root).len(), 2, "still recorded");
        // A second distinct error is offered (2 per day) …
        assert!(
            on_error_at(
                &root,
                ReportsAuto::Ask,
                Surface::Cli,
                "collect",
                "verify crashed",
                None,
                t0 + 120
            )
            .is_some()
        );
        // … a third distinct one is not.
        assert_eq!(
            on_error_at(
                &root,
                ReportsAuto::Ask,
                Surface::Mcp,
                "get_job",
                "store locked",
                None,
                t0 + 180
            ),
            None
        );
        // A day later the cap has room again; the first error is still in its 7-day quiet window.
        assert_eq!(
            on_error_at(
                &root,
                ReportsAuto::Ask,
                Surface::Mcp,
                "award_claim",
                "relay closed the socket",
                None,
                t0 + DAY_SECS + 1
            ),
            None
        );
        assert!(
            on_error_at(
                &root,
                ReportsAuto::Ask,
                Surface::Mcp,
                "get_job",
                "store locked",
                None,
                t0 + DAY_SECS + 2
            )
            .is_some()
        );
        // After 7 days it is offered again, unless it was reported.
        let entry = load(&root)[0].clone();
        mark_reported(&root, &[entry], t0 + DAY_SECS + 3);
        assert_eq!(
            on_error_at(
                &root,
                ReportsAuto::Ask,
                Surface::Mcp,
                "award_claim",
                "relay closed the socket",
                None,
                t0 + OFFER_QUIET_SECS + DAY_SECS * 2
            ),
            None,
            "reported fingerprints are never offered again"
        );
        assert!(
            on_error_at(
                &root,
                ReportsAuto::Ask,
                Surface::Mcp,
                "collect",
                "verify crashed",
                None,
                t0 + OFFER_QUIET_SECS + DAY_SECS * 2
            )
            .is_some()
        );
        // `never`: recorded, never offered.
        let quiet = temp_root("hints-never");
        assert_eq!(
            on_error_at(
                &quiet,
                ReportsAuto::Never,
                Surface::Mcp,
                "get_job",
                "boom",
                None,
                t0
            ),
            None
        );
        assert_eq!(load(&quiet).len(), 1);
    }

    #[test]
    fn cli_commands_recorded_are_named_without_values() {
        let args = |list: &[&str]| -> Vec<String> {
            std::iter::once("maxplayer")
                .chain(list.iter().copied())
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(
            cli_command(&args(&["wallet", "send", "100"])).as_deref(),
            Some("wallet send")
        );
        assert_eq!(
            cli_command(&args(&[
                "collect",
                "3bf0c63fcb93463407af97a5e5ee64fa883d107ef9e558472c4eb9aaaefa459d"
            ]))
            .as_deref(),
            Some("collect")
        );
        assert_eq!(
            cli_command(&args(&["account", "status", "--json"])).as_deref(),
            Some("account status")
        );
        for skipped in [
            &["buyer", "serve"][..],
            &["seller", "serve"],
            &["team", "watch", "crew"],
            &["buyer"],
            &["mcp"],
            &["doctor"],
            &["report", "x"],
            &["skill"],
        ] {
            assert_eq!(cli_command(&args(skipped)), None, "{skipped:?}");
        }
    }

    #[test]
    fn after_cli_failure_records_in_the_named_home_and_prints_the_hint() {
        let root = temp_root("cli");
        maxplayer_core::home::bootstrap(&root).unwrap();
        let args: Vec<String> = [
            "maxplayer",
            "wallet",
            "reconcile",
            "--home",
            root.to_str().unwrap(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let mut err = Vec::new();
        after_cli_failure(&args, "wallet db is locked by another writer", &mut err);
        let entries = load(&root);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].command, "wallet reconcile");
        let text = String::from_utf8(err).unwrap();
        assert!(
            text.contains(&format!("maxplayer report --error {}", entries[0].id)),
            "{text}"
        );
        // A home that was never initialized is left alone.
        let bare = temp_root("cli-bare");
        let args: Vec<String> = [
            "maxplayer",
            "wallet",
            "reconcile",
            "--home",
            bare.to_str().unwrap(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        after_cli_failure(&args, "boom", &mut Vec::new());
        assert!(!bare.join(RING_FILE).exists());
    }

    #[test]
    fn the_tee_passes_through_and_keeps_the_last_line() {
        let mut sink = Vec::new();
        let mut tee = StderrTee::new(&mut sink);
        write!(tee, "warning: first\nerror: the real one\n\n").unwrap();
        let (_, last) = tee.into_parts();
        assert_eq!(last, "error: the real one");
        assert_eq!(
            String::from_utf8(sink).unwrap(),
            "warning: first\nerror: the real one\n\n"
        );
    }

    /// The job a call was about is kept in the ring only when it is a job id, and a line written by
    /// an older version still loads.
    #[test]
    fn an_error_remembers_its_job() {
        let root = temp_root("job");
        let job = "ab".repeat(32);
        for job_id in [Some(job.as_str()), Some("prep_1"), None] {
            on_error_at(
                &root,
                ReportsAuto::Never,
                Surface::Mcp,
                "get_job",
                "store locked",
                job_id,
                5,
            );
        }
        let message = format!("award for {job} vanished");
        record(&root, "serve", &message, &Redactor::default(), 6).unwrap();
        let entries = load(&root);
        let about: Vec<bool> = entries.iter().map(|e| e.is_about(&job)).collect();
        assert_eq!(about, [true, false, false, true]);
        assert!(entries[0].to_payload().get("job_id").is_none());
        let old = r#"{"id":"err_0","at":1,"command":"c","code":"x","message":"m","version":"0"}"#;
        std::fs::write(root.join(RING_FILE), old).unwrap();
        assert_eq!(load(&root)[0].job_id, None);
    }

    /// Only commands whose hex arguments are job ids: a hex argument elsewhere may be a key.
    #[test]
    fn a_cli_job_id_comes_only_from_job_commands() {
        let job = "cd".repeat(32);
        let of = |words: &[&str]| {
            let args: Vec<String> = words.iter().map(|w| w.to_string()).collect();
            cli_job_id(&args).map(str::to_owned)
        };
        assert_eq!(of(&["maxplayer", "collect", &job]), Some(job.clone()));
        assert_eq!(
            of(&["maxplayer", "delivery", "read", "--job", &job]),
            Some(job.clone())
        );
        assert_eq!(of(&["maxplayer", "collect"]), None);
        assert_eq!(of(&["maxplayer", "account", "import", &job]), None);
        assert_eq!(of(&["maxplayer"]), None);
    }
}
