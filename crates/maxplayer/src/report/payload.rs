//! The report payload (docs/specs/maxplayer-report.md §3) and the call that sends it (§6).
//!
//! The payload is built only from structured data this binary already holds: its version and
//! build, the home's config (relay, default mint, role), `maxplayer doctor` rows, the buyer's view
//! of one job, and the error ring. It never reads key files, wallet databases or environment
//! variables into the payload (the one exception is `$HOME`, read only to replace it with `~`).
//! Every string then goes through [`Redactor`], and the result is what the user approves: the CLI
//! and the MCP tool send exactly the bytes they previewed.
//!
//! Everything that touches the machine (nix probe, doctor, daemon, job store) sits behind
//! [`Sources`], and sending behind [`Sink`], so the consent paths are tested with no network.

use std::path::Path;
use std::time::Duration;

use maxplayer_core::home::{MaxplayerHome, ReportsAuto};
use serde_json::{Value, json};

use super::redact::{Counts, Redactor};
use super::ring::{self, ErrorEntry, Surface};

/// The service refuses a larger body (spec §3), and in production nginx answers a larger one with its
/// own HTML 413 before the service sees it, so the cap is enforced here, before sending.
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// The service's `summary` limit (`MAX_SUMMARY_CHARS` in maxplayer-registration).
const SUMMARY_MAX_CHARS: usize = 2000;
/// The service's limit on `errors` entries (`MAX_ERRORS`).
pub const MAX_ERRORS: usize = 5;
const DETAIL_MAX_CHARS: usize = 1000;
const CONTENT_MAX_CHARS: usize = 16 * 1024;
const MAX_EVENT_IDS: usize = 20;
/// Spec §12.3 (client-side limits): a daemon report's `log_tail` holds at most this many lines…
pub const LOG_TAIL_MAX_LINES: usize = 200;
/// …of at most this many UTF-8 bytes in total, counted before JSON escaping…
pub const LOG_TAIL_MAX_BYTES: usize = 32 * 1024;
/// …each cut to this many characters after redaction.
pub const LOG_LINE_MAX_CHARS: usize = 500;
/// A report a person reads before it is sent carries less: this many lines of the buyer daemon's
/// log…
const DAEMON_LOG_LINES: usize = 100;
/// …of at most this many bytes in total (spec §3).
const DAEMON_LOG_BYTES: usize = 16 * 1024;

/// Which ring entries a report carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorChoice {
    /// None named: those of the reported job, then the newest (possibly none).
    Recent,
    /// `--last-error`: the newest one; the ring must not be empty.
    Last,
    /// `--error <id>` / MCP `error_id`.
    Id(String),
}

/// What the agent asked to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// Free text written by the agent (`None`: an error-ring report).
    pub summary: Option<String>,
    pub job_id: Option<String>,
    pub errors: ErrorChoice,
    pub include_job_content: bool,
    pub surface: Surface,
    /// `name/version` from the MCP client's `initialize`, when there is one.
    pub mcp_client: Option<String>,
}

impl Request {
    /// Spec §5: with `reports.auto = "always"`, a report made only of error-ring entries (no
    /// summary written by the agent, no job content) goes out without a prompt. Everything else
    /// asks.
    pub fn may_send_without_asking(&self, auto: ReportsAuto) -> bool {
        auto == ReportsAuto::Always && self.summary.is_none() && !self.include_job_content
    }
}

/// One doctor row (spec §3 `doctor[]`, plus the `status` and `hint` the service also accepts:
/// `ok` alone cannot tell a WARN from a FAIL).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorRow {
    pub check: String,
    pub ok: bool,
    pub status: String,
    pub detail: String,
    pub hint: Option<String>,
}

/// Everything a payload reads from the machine.
pub trait Sources {
    /// `npm`, `nix`, `docker` or `binary`.
    fn install(&self) -> &'static str;
    fn nix(&self) -> bool;
    fn daemon_running(&self, home: &MaxplayerHome) -> bool;
    fn doctor(&self, home: &MaxplayerHome) -> Vec<DoctorRow>;
    /// The `job` object for `job_id` (see [`job_from_view`]).
    fn job(
        &self,
        home: &MaxplayerHome,
        job_id: &str,
        include_content: bool,
    ) -> Result<Value, String>;
    /// The buyer daemon's log lines on this home, oldest first (raw: the builder redacts them).
    fn daemon_log(&self, home: &MaxplayerHome) -> Vec<String>;
    fn redactor(&self) -> Redactor;
}

/// A built payload and the ring entries it carries (marked reported once it is sent).
#[derive(Debug, Clone)]
pub struct Built {
    pub payload: Value,
    pub errors: Vec<ErrorEntry>,
}

/// `text` in at most `max_chars` characters, the last one `…` when it was cut.
fn cut(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        text.chars()
            .take(max_chars.saturating_sub(1))
            .collect::<String>()
            + "…"
    }
}

/// `buyer`, `seller` or `both`: a `[seller]` section makes a seller, a buyer store makes a buyer.
pub fn role(home: &MaxplayerHome) -> &'static str {
    let seller = home.config.seller.is_some();
    let buyer = home
        .root
        .join(maxplayer_core::buyer::STATE_DB_FILE)
        .exists();
    match (seller, buyer) {
        (true, true) => "both",
        (true, false) => "seller",
        _ => "buyer",
    }
}

/// The first 8 characters of the build commit (`unknown` stays `unknown`).
fn short_commit() -> String {
    let commit = crate::build_stamp::build_commit().trim();
    if commit.len() > 8 && commit.chars().all(|c| c.is_ascii_hexdigit()) {
        commit[..8].to_owned()
    } else {
        commit.to_owned()
    }
}

/// The ring entries a report carries, at most [`MAX_ERRORS`]: the named one, then those of the
/// reported job, then the newest. The reporter often names none, or an old one, so the errors that
/// belong to the job go along by themselves.
fn select_errors(
    root: &Path,
    choice: &ErrorChoice,
    job_id: Option<&str>,
) -> Result<Vec<ErrorEntry>, String> {
    let ring = ring::newest_first(root);
    let named = match choice {
        ErrorChoice::Recent => None,
        ErrorChoice::Last => Some(ring.first().ok_or(
            "The error ring is empty, so there is no last error to report. Describe what went \
             wrong instead: `maxplayer report \"<what went wrong>\"`.",
        )?),
        ErrorChoice::Id(id) => Some(ring.iter().find(|e| e.id == *id).ok_or_else(|| {
            format!(
                "No error {id} in this home's error ring (it keeps the last {}; `maxplayer report \
                 errors` lists them).",
                ring::RING_CAP
            )
        })?),
    };
    let of_job = ring
        .iter()
        .filter(|e| job_id.is_some_and(|id| e.is_about(id)));
    let mut picked: Vec<ErrorEntry> = Vec::new();
    for entry in named.into_iter().chain(of_job).chain(&ring) {
        if picked.len() < MAX_ERRORS && !picked.iter().any(|p| p.id == entry.id) {
            picked.push(entry.clone());
        }
    }
    Ok(picked)
}

/// Unix seconds of a stamped log line.
fn line_time(line: &str) -> Option<u64> {
    let (stamp, _) = maxplayer_core::oplog::split_stamp(line)?;
    let at = chrono::DateTime::parse_from_rfc3339(stamp).ok()?;
    u64::try_from(at.timestamp()).ok()
}

/// The part of the buyer daemon's log that goes with a report, oldest first: lines that name the job,
/// lines around each attached error, other lines that read as a failure, then the newest, until
/// [`DAEMON_LOG_LINES`] or [`DAEMON_LOG_BYTES`]. A message that repeats (ids and numbers aside) is
/// taken a few times at most, so one noisy failure cannot push out the others. Raw lines: the
/// builder redacts and cuts them.
fn select_daemon_log(lines: &[String], error_times: &[u64], job_id: Option<&str>) -> Vec<String> {
    const PER_JOB: usize = 40;
    const PER_ERROR: usize = 12;
    const SAME_MESSAGE: usize = 3;
    const FAILURE_WORDS: [&str; 7] = [
        "error",
        "fail",
        "refused",
        "panic",
        "warn",
        "timed out",
        "could not",
    ];
    // A failure is logged just before the call that hit it returns and is recorded.
    const BEFORE: u64 = 60;
    const AFTER: u64 = 5;

    let newest = || (0..lines.len()).rev();
    let mut order: Vec<usize> = Vec::new();
    if let Some(id) = job_id {
        order.extend(newest().filter(|i| lines[*i].contains(id)).take(PER_JOB));
    }
    if !error_times.is_empty() {
        let times: Vec<Option<u64>> = lines.iter().map(|line| line_time(line)).collect();
        for at in error_times {
            let near = at.saturating_sub(BEFORE)..=at + AFTER;
            order.extend(
                newest()
                    .filter(|i| times[*i].is_some_and(|t| near.contains(&t)))
                    .take(PER_ERROR),
            );
        }
    }
    let specific = order.len();
    order.extend(newest().filter(|i| {
        let lower = lines[*i].to_lowercase();
        FAILURE_WORDS.iter().any(|word| lower.contains(word))
    }));
    order.extend(newest());

    let mut picked = std::collections::BTreeSet::new();
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut bytes = 0;
    for (rank, index) in order.into_iter().enumerate() {
        if picked.len() == DAEMON_LOG_LINES {
            break;
        }
        if picked.contains(&index) {
            continue;
        }
        let line = &lines[index];
        let same = seen.entry(message_shape(line)).or_default();
        // As sent: cut to characters, counted in bytes.
        let len = cut(line, LOG_LINE_MAX_CHARS).len();
        if (rank >= specific && *same >= SAME_MESSAGE) || bytes + len > DAEMON_LOG_BYTES {
            continue;
        }
        *same += 1;
        bytes += len;
        picked.insert(index);
    }
    picked.into_iter().map(|i| lines[i].clone()).collect()
}

/// A log line without its stamp, and without the words that hold a digit (ids, counts, times).
fn message_shape(line: &str) -> String {
    let message = maxplayer_core::oplog::split_stamp(line).map_or(line, |(_, message)| message);
    message
        .split_whitespace()
        .filter(|word| !word.contains(|c: char| c.is_ascii_digit()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build the payload for `request` on `home`: collected, redacted, capped at [`MAX_BODY_BYTES`].
pub fn build(
    home: &MaxplayerHome,
    request: &Request,
    sources: &dyn Sources,
) -> Result<Built, String> {
    let errors = select_errors(&home.root, &request.errors, request.job_id.as_deref())?;
    let summary = match request.summary.as_deref().map(str::trim) {
        Some(text) if !text.is_empty() => cut(text, SUMMARY_MAX_CHARS),
        Some(_) => return Err("The summary is empty: say in one line what went wrong.".to_owned()),
        // An error-ring report has no free text; the service still gets a title from the error.
        None => match errors.first() {
            Some(entry) => format!("{} in {}", entry.code, entry.command),
            None => {
                return Err(
                    "Nothing to report: say what went wrong (`maxplayer report \"<what \
                            went wrong>\"`), or name an error from `maxplayer report errors`."
                        .to_owned(),
                );
            }
        },
    };
    let job = match &request.job_id {
        None => Value::Null,
        Some(id) => sources
            .job(home, id, request.include_job_content)
            .unwrap_or_else(|error| unreadable_job(id, &error)),
    };
    // Spec §5: `reports.auto = "always"` agreed to error-ring entries, not to log lines, so a report
    // nobody looks at before it goes out has none.
    let log_tail = if request.may_send_without_asking(home.config.reports.auto) {
        Vec::new()
    } else {
        let times: Vec<u64> = errors.iter().map(|e| e.at).collect();
        select_daemon_log(&sources.daemon_log(home), &times, request.job_id.as_deref())
    };
    assemble(
        home,
        summary,
        request.surface,
        request.mcp_client.clone(),
        job,
        errors,
        (!log_tail.is_empty()).then_some(log_tail),
        sources,
    )
}

/// A seller daemon's automatic report (spec §12.3): the generated `summary`, `surface = "daemon"`,
/// the seller's view of the job (`content` always null), the one triggering ring entry and, unless
/// the server refused it this run, the raw `log_tail` lines (redacted and cut here).
pub fn build_daemon(
    home: &MaxplayerHome,
    summary: &str,
    entry: &ErrorEntry,
    mut job: Value,
    log_tail: Option<Vec<String>>,
    sources: &dyn Sources,
) -> Result<Built, String> {
    if job.is_object() {
        job["content"] = Value::Null;
    }
    assemble(
        home,
        cut(summary, SUMMARY_MAX_CHARS),
        Surface::Daemon,
        None,
        job,
        vec![entry.clone()],
        log_tail,
        sources,
    )
}

/// The payload from its parts: collected, redacted, capped at [`MAX_BODY_BYTES`].
#[allow(clippy::too_many_arguments)]
fn assemble(
    home: &MaxplayerHome,
    summary: String,
    surface: Surface,
    mcp_client: Option<String>,
    job: Value,
    errors: Vec<ErrorEntry>,
    log_tail: Option<Vec<String>>,
    sources: &dyn Sources,
) -> Result<Built, String> {
    let role = role(home);
    // Spec §3: doctor does not apply to a buyer-only home.
    let doctor: Vec<Value> = if role == "buyer" {
        Vec::new()
    } else {
        sources
            .doctor(home)
            .into_iter()
            .map(|row| {
                json!({
                    "check": row.check,
                    "ok": row.ok,
                    "status": row.status,
                    "detail": cut(&row.detail, DETAIL_MAX_CHARS),
                    "hint": row.hint.map(|h| cut(&h, DETAIL_MAX_CHARS)),
                })
            })
            .collect()
    };
    let mut payload = json!({
        "v": 1,
        "summary": summary,
        "client": {
            "version": maxplayer_core::version(),
            "commit": short_commit(),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "install": sources.install(),
            "surface": match surface {
                Surface::Cli => "cli",
                Surface::Mcp => "mcp",
                Surface::Daemon => "daemon",
            },
            "mcp_client": mcp_client,
        },
        "home": {
            "role": role,
            "relay": home.config.relay_url,
            "mint": home.config.default_mint(),
            "nix": sources.nix(),
            "daemon_running": sources.daemon_running(home),
        },
        "doctor": doctor,
        "job": job,
        "errors": errors.iter().map(ErrorEntry::to_payload).collect::<Vec<_>>(),
    });
    if let Some(lines) = log_tail {
        payload["log_tail"] = json!(lines);
    }
    let mut counts = Counts::default();
    // Every string, log lines included, goes through the redactor before any line is cut: a cut
    // first could split a secret into a piece the patterns no longer match.
    sources.redactor().scrub_json(&mut payload, &mut counts);
    // Ring messages were redacted when they were recorded; count what that replaced too.
    for entry in &errors {
        counts.merge(&entry.redactions);
    }
    payload["redactions"] = counts.to_json();
    if let Some(Value::Array(lines)) = payload.get_mut("log_tail") {
        limit_log_tail(lines);
    }
    fit(&mut payload)?;
    Ok(Built { payload, errors })
}

/// Spec §12.3: each (already redacted) line cut to [`LOG_LINE_MAX_CHARS`], then the oldest lines
/// dropped until at most [`LOG_TAIL_MAX_LINES`] lines of at most [`LOG_TAIL_MAX_BYTES`] remain.
pub fn limit_log_tail(lines: &mut Vec<Value>) {
    let mut kept: Vec<String> = lines
        .iter()
        .filter_map(Value::as_str)
        .map(|line| cut(line, LOG_LINE_MAX_CHARS))
        .collect();
    let mut total: usize = kept.iter().map(String::len).sum();
    let mut skip = 0;
    while skip < kept.len()
        && (kept.len() - skip > LOG_TAIL_MAX_LINES || total > LOG_TAIL_MAX_BYTES)
    {
        total -= kept[skip].len();
        skip += 1;
    }
    kept.drain(..skip);
    *lines = kept.into_iter().map(Value::String).collect();
}

fn unreadable_job(job_id: &str, error: &str) -> Value {
    json!({
        "id": job_id, "event_ids": [], "state": format!("unknown ({})", cut(error, 200)),
        "review": null, "seller": null, "price_sats": null, "content": null,
    })
}

fn body_len(payload: &Value) -> usize {
    serde_json::to_vec(payload)
        .map(|b| b.len())
        .unwrap_or(usize::MAX)
}

/// Cut the payload under [`MAX_BODY_BYTES`], largest and least needed parts first: a daemon
/// report's oldest log lines, then its oldest errors beyond the first (spec §12.3), then job content,
/// doctor details, error messages and the summary.
pub fn fit(payload: &mut Value) -> Result<(), String> {
    if let Some(Value::Array(lines)) = payload.get("log_tail") {
        let mut drop = 0;
        let total = lines.len();
        // Halve the search instead of re-serializing once per line: the body shrinks monotonically
        // with each dropped line, so the smallest drop that fits is found in log2(lines) passes.
        let fits_after = |payload: &Value, drop: usize| {
            let mut trial = payload.clone();
            if let Some(Value::Array(lines)) = trial.get_mut("log_tail") {
                lines.drain(..drop);
            }
            body_len(&trial) <= MAX_BODY_BYTES
        };
        if !fits_after(payload, 0) {
            let (mut low, mut high) = (1, total);
            while low < high {
                let mid = (low + high) / 2;
                if fits_after(payload, mid) {
                    high = mid;
                } else {
                    low = mid + 1;
                }
            }
            drop = low;
        }
        if let Some(Value::Array(lines)) = payload.get_mut("log_tail") {
            lines.drain(..drop.min(lines.len()));
        }
        // Then the oldest errors beyond the first (the triggering one stays).
        while body_len(payload) > MAX_BODY_BYTES {
            match payload.get_mut("errors") {
                Some(Value::Array(errors)) if errors.len() > 1 => {
                    errors.pop();
                }
                _ => break,
            }
        }
    }
    let steps: [(&str, usize); 4] = [
        ("content", 2_000),
        ("doctor", 200),
        ("errors", 200),
        ("summary", 1_000),
    ];
    for (part, max) in steps {
        if body_len(payload) <= MAX_BODY_BYTES {
            return Ok(());
        }
        match part {
            "content" => {
                if let Some(Value::String(text)) = payload.pointer_mut("/job/content") {
                    *text = cut(text, max);
                }
            }
            "doctor" | "errors" => {
                let field = if part == "doctor" {
                    "detail"
                } else {
                    "message"
                };
                if let Some(Value::Array(rows)) = payload.get_mut(part) {
                    for row in rows {
                        if let Some(Value::String(text)) = row.get_mut(field) {
                            *text = cut(text, max);
                        }
                    }
                }
            }
            _ => {
                if let Some(Value::String(text)) = payload.get_mut("summary") {
                    *text = cut(text, max);
                }
            }
        }
    }
    if body_len(payload) <= MAX_BODY_BYTES {
        Ok(())
    } else {
        Err(format!(
            "The report is larger than {} KiB even after cutting it down.",
            MAX_BODY_BYTES / 1024
        ))
    }
}

fn is_hex64(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// The `job` object (spec §3) from the buyer daemon's `get_job` answer: the event ids triage can
/// look up, where the job stands, the review, the seller and the price. `content` (the job text and
/// the delivered answer) only with `include_content`.
pub fn job_from_view(job_id: &str, view: &Value, include_content: bool) -> Value {
    let awarded = view.get("awarded").filter(|a| a.is_object());
    let offer = view.get("offer").filter(|o| o.is_object());
    let mut event_ids: Vec<String> = Vec::new();
    let mut push = |id: Option<&str>| {
        if let Some(id) = id.filter(|id| is_hex64(id))
            && !event_ids.iter().any(|known| known == id)
            && event_ids.len() < MAX_EVENT_IDS
        {
            event_ids.push(id.to_owned());
        }
    };
    push(offer.and_then(|o| o["event_id"].as_str()));
    push(awarded.and_then(|a| a["award_event_id"].as_str()));
    for claim in view["claims"].as_array().into_iter().flatten() {
        push(claim["claim_id"].as_str());
    }
    for result in view["results"].as_array().into_iter().flatten() {
        push(result["result_id"].as_str());
    }
    let state = view["settlement"]["state"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let has = |key: &str| view[key].as_array().is_some_and(|a| !a.is_empty());
            if view["publish_refused"].is_string() {
                "publish_refused"
            } else if awarded.is_some() {
                "awarded"
            } else if has("results") {
                "delivered"
            } else if has("claims") {
                "claimed"
            } else if offer.is_some() {
                "open"
            } else {
                "unknown"
            }
            .to_owned()
        });
    let seller = awarded
        .and_then(|a| a["seller_pubkey"].as_str())
        .or_else(|| offer.and_then(|o| o["seller_pubkey"].as_str()));
    let review = match view["review_status"].as_object() {
        Some(map) if !map.is_empty() => match seller.and_then(|s| map.get(s)) {
            Some(status) => status.clone(),
            None if map.len() == 1 => map.values().next().cloned().unwrap_or(Value::Null),
            None => Value::String(
                map.iter()
                    .map(|(k, v)| format!("{}={}", &k[..k.len().min(8)], v.as_str().unwrap_or("?")))
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        },
        _ => Value::Null,
    };
    let price = awarded
        .and_then(|a| a["amount_sats"].as_u64())
        .or_else(|| offer.and_then(|o| o["amount_sats"].as_u64()));
    let content = if include_content {
        let mut parts = Vec::new();
        if let Some(task) = offer.and_then(|o| o["task"].as_str()) {
            parts.push(format!("task:\n{task}"));
        }
        if let Some(output) = offer
            .and_then(|o| o["output"].as_str())
            .filter(|o| !o.is_empty())
        {
            parts.push(format!("output:\n{output}"));
        }
        for result in view["results"].as_array().into_iter().flatten() {
            if let Some(answer) = result["inline_answer"].as_str() {
                parts.push(format!("delivery:\n{answer}"));
            } else if let Some(commit) = result["commit_oid"].as_str() {
                parts.push(format!("delivery: git commit {commit}"));
            }
        }
        if parts.is_empty() {
            Value::Null
        } else {
            Value::String(cut(&parts.join("\n\n"), CONTENT_MAX_CHARS))
        }
    } else {
        Value::Null
    };
    json!({
        "id": job_id,
        "event_ids": event_ids,
        "state": state,
        "review": review,
        "seller": seller,
        "price_sats": price,
        "content": content,
    })
}

/// How this binary was installed, from where it runs: a nix store path, an npm package, a
/// container, or anything else (`binary`: install.sh, a release download, a source build).
pub fn install_kind(exe: &Path, in_container: bool) -> &'static str {
    if exe.starts_with("/nix/store") {
        "nix"
    } else if exe.components().any(|c| c.as_os_str() == "node_modules") {
        "npm"
    } else if in_container {
        "docker"
    } else {
        "binary"
    }
}

/// The real machine. `doctor_timeout` bounds the doctor run: a seller's sandbox probes can be slow
/// and the MCP tool has a deadline.
pub struct LiveSources {
    pub doctor_timeout: Duration,
}

impl Sources for LiveSources {
    fn install(&self) -> &'static str {
        let exe = std::env::current_exe().unwrap_or_default();
        let in_container = ["/.dockerenv", "/run/.containerenv"]
            .iter()
            .any(|marker| Path::new(marker).exists());
        install_kind(&exe, in_container)
    }

    fn nix(&self) -> bool {
        std::process::Command::new("nix")
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn daemon_running(&self, home: &MaxplayerHome) -> bool {
        crate::daemon::serving(
            &crate::daemon::socket_path(home),
            &home.root.join(maxplayer_core::buyer::LOCK_FILE),
        )
    }

    fn doctor(&self, home: &MaxplayerHome) -> Vec<DoctorRow> {
        let (tx, rx) = std::sync::mpsc::channel();
        let home = home.clone();
        // The thread is left to finish on its own if it overruns; the report says so instead of
        // waiting for it.
        std::thread::spawn(move || {
            let rows = crate::doctor::report_rows(&home)
                .into_iter()
                .map(|r| DoctorRow {
                    check: r.check,
                    ok: r.ok,
                    status: r.status.to_owned(),
                    detail: r.detail,
                    hint: r.hint,
                })
                .collect::<Vec<_>>();
            let _ = tx.send(rows);
        });
        rx.recv_timeout(self.doctor_timeout).unwrap_or_else(|_| {
            vec![DoctorRow {
                check: "doctor".to_owned(),
                ok: false,
                status: "FAIL".to_owned(),
                detail: format!("did not finish within {}s", self.doctor_timeout.as_secs()),
                hint: Some("run `maxplayer doctor` to see which check is slow".to_owned()),
            }]
        })
    }

    /// The daemon's own `get_job` when a daemon is serving this home (never started for a report);
    /// otherwise what the local buyer store knows.
    fn job(
        &self,
        home: &MaxplayerHome,
        job_id: &str,
        include_content: bool,
    ) -> Result<Value, String> {
        if self.daemon_running(home) {
            let view = crate::daemon::call(
                &crate::daemon::socket_path(home),
                "get_job",
                json!({ "job_id": job_id }),
            )?;
            return Ok(job_from_view(job_id, &view, include_content));
        }
        let db = home.root.join(maxplayer_core::buyer::STATE_DB_FILE);
        if !db.exists() {
            return Err("no buyer store on this home".to_owned());
        }
        let store =
            maxplayer_core::buyer::store::BuyerStore::open(&db).map_err(|e| e.to_string())?;
        let award = store.award_record(job_id).map_err(|e| e.to_string())?;
        let reservation = store.reservation(job_id).map_err(|e| e.to_string())?;
        let state = match (&award, reservation) {
            (_, Some((state, _))) => format!("reservation {} (daemon not running)", state.as_str()),
            (Some(_), None) => "awarded (daemon not running)".to_owned(),
            (None, None) => "not in the local store (daemon not running)".to_owned(),
        };
        Ok(json!({
            "id": job_id,
            "event_ids": award.as_ref().map(|a| vec![a.award_event_id.clone()]).unwrap_or_default(),
            "state": state,
            "review": null,
            "seller": award.as_ref().map(|a| a.seller_pubkey.clone()),
            "price_sats": award.as_ref().map(|a| a.amount_sats),
            "content": null,
        }))
    }

    fn daemon_log(&self, home: &MaxplayerHome) -> Vec<String> {
        maxplayer_core::oplog::read_disk_log(&home.root.join(maxplayer_core::oplog::BUYER_LOG_FILE))
    }

    fn redactor(&self) -> Redactor {
        Redactor::for_this_user()
    }
}

/// A refused or failed send: a stable code and the message to show.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SendError {
    pub code: String,
    pub message: String,
    /// The service's `Retry-After` on a 429 (spec §12.4 waits for it once).
    pub retry_after_secs: Option<u64>,
}

/// Send an approved payload. A service older than `log_tail` answers `invalid_body` to it: then the
/// same payload goes once more without the log lines, which is less than what was approved.
pub fn send(sink: &dyn Sink, payload: &Value) -> Result<String, SendError> {
    match sink.send(payload) {
        Err(error) if error.code == "invalid_body" && payload.get("log_tail").is_some() => {
            let mut without = payload.clone();
            if let Some(map) = without.as_object_mut() {
                map.remove("log_tail");
            }
            sink.send(&without)
        }
        result => result,
    }
}

/// Where an approved payload goes.
pub trait Sink {
    /// The stored report's id (`rpt_…`).
    fn send(&self, payload: &Value) -> Result<String, SendError>;
}

/// `POST /account/report` on the home's registration service, signed (NIP-98) with the home key.
pub struct RegistrationSink<'a> {
    pub home: &'a MaxplayerHome,
    pub timeout: Duration,
}

impl Sink for RegistrationSink<'_> {
    fn send(&self, payload: &Value) -> Result<String, SendError> {
        use maxplayer_core::registration::{LINK_COMMAND, RegistrationClient};
        let local = |message: String| SendError {
            code: "home".to_owned(),
            message,
            retry_after_secs: None,
        };
        let secret = maxplayer_core::home::read_secret_key_hex(self.home)
            .map_err(|e| local(e.to_string()))?;
        let keys = nostr_sdk::prelude::Keys::parse(&secret)
            .map_err(|_| local("the home key is not a valid key".to_owned()))?;
        let failed = |error: maxplayer_core::registration::RegistrationError| SendError {
            code: error.json_code().to_owned(),
            message: error.message_for(LINK_COMMAND),
            retry_after_secs: match &error {
                maxplayer_core::registration::RegistrationError::Api(api) => api.retry_after_secs,
                _ => None,
            },
        };
        let client = RegistrationClient::with_timeout(
            &self.home.config.registration_url,
            keys,
            self.timeout,
        )
        .map_err(failed)?;
        client
            .file_report(payload)
            .map(|filed| filed.id)
            .map_err(failed)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Machine facts fixed for a test; records whether doctor ran.
    pub(crate) struct FakeSources {
        pub doctor_calls: RefCell<usize>,
        pub job: Value,
        pub log: Vec<String>,
    }

    impl Default for FakeSources {
        fn default() -> Self {
            Self {
                doctor_calls: RefCell::new(0),
                job: json!({"offer": {"event_id": "a".repeat(64), "task": "write a haiku", "output": "", "amount_sats": 21, "seller_pubkey": "b".repeat(64)}}),
                log: Vec::new(),
            }
        }
    }

    impl Sources for FakeSources {
        fn install(&self) -> &'static str {
            "binary"
        }
        fn nix(&self) -> bool {
            true
        }
        fn daemon_running(&self, _: &MaxplayerHome) -> bool {
            false
        }
        fn doctor(&self, _: &MaxplayerHome) -> Vec<DoctorRow> {
            *self.doctor_calls.borrow_mut() += 1;
            vec![DoctorRow {
                check: "relay".into(),
                ok: false,
                status: "WARN".into(),
                detail: "reached /home/alice/x slowly".into(),
                hint: Some("check the relay".into()),
            }]
        }
        fn job(&self, _: &MaxplayerHome, job_id: &str, include: bool) -> Result<Value, String> {
            Ok(job_from_view(job_id, &self.job, include))
        }
        fn daemon_log(&self, _: &MaxplayerHome) -> Vec<String> {
            self.log.clone()
        }
        fn redactor(&self) -> Redactor {
            Redactor::new(Some(Path::new("/home/alice")))
        }
    }

    pub(crate) fn temp_home(label: &str) -> MaxplayerHome {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "maxplayer-report-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        maxplayer_core::home::bootstrap(&root).expect("bootstrap")
    }

    pub(crate) fn request(summary: Option<&str>) -> Request {
        Request {
            summary: summary.map(str::to_owned),
            job_id: None,
            errors: ErrorChoice::Recent,
            include_job_content: false,
            surface: Surface::Cli,
            mcp_client: None,
        }
    }

    fn keys(value: &Value) -> Vec<String> {
        let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }

    /// The registration service's validation of a report body (`report::parse` in
    /// crates/maxplayer-registration, commit a2d50cdf, plus `log_tail` from #1712 / spec §12.5),
    /// restated: that crate is its own workspace, so its types cannot be deserialized into here.
    /// `deny_unknown_fields` on every fixed object, `v` = 1, a 1-2000 character summary,
    /// `client.version` required, at most 5 errors, at most 200 `log_tail` strings.
    pub(crate) fn server_rules_v1(p: &Value) -> Result<(), String> {
        fn fields(
            v: &Value,
            what: &str,
            allowed: &[&str],
            required: &[&str],
        ) -> Result<(), String> {
            let map = v.as_object().ok_or(format!("{what} is not an object"))?;
            if let Some(k) = map.keys().find(|k| !allowed.contains(&k.as_str())) {
                return Err(format!("{what}: unknown field {k}"));
            }
            match required.iter().find(|r| !map.contains_key(**r)) {
                Some(r) => Err(format!("{what}: missing {r}")),
                None => Ok(()),
            }
        }
        let opt_str = |v: &Value, what: &str| match v {
            Value::Null | Value::String(_) => Ok(()),
            _ => Err(format!("{what} is not a string")),
        };
        fields(
            p,
            "payload",
            &[
                "v",
                "summary",
                "client",
                "home",
                "doctor",
                "job",
                "errors",
                "redactions",
                "log_tail",
            ],
            &["v", "summary", "client"],
        )?;
        if !p["log_tail"].is_null() {
            let lines = p["log_tail"].as_array().ok_or("log_tail is not a list")?;
            if lines.len() > 200 || !lines.iter().all(Value::is_string) {
                return Err("log_tail".into());
            }
        }
        if p["v"] != 1 {
            return Err("v is not 1".into());
        }
        let summary = p["summary"]
            .as_str()
            .ok_or("summary is not a string")?
            .trim();
        if summary.is_empty() || summary.chars().count() > 2000 {
            return Err("summary is empty or over 2000 characters".into());
        }
        let client = &p["client"];
        fields(
            client,
            "client",
            &[
                "version",
                "commit",
                "os",
                "arch",
                "install",
                "surface",
                "mcp_client",
            ],
            &["version"],
        )?;
        client["version"]
            .as_str()
            .ok_or("client.version is not a string")?;
        for (k, v) in client.as_object().unwrap() {
            opt_str(v, &format!("client.{k}"))?;
        }
        if !p["home"].is_null() {
            fields(
                &p["home"],
                "home",
                &["role", "relay", "mint", "nix", "daemon_running"],
                &[],
            )?;
            for k in ["role", "relay", "mint"] {
                opt_str(&p["home"][k], k)?;
            }
            for k in ["nix", "daemon_running"] {
                if !(p["home"][k].is_null() || p["home"][k].is_boolean()) {
                    return Err(format!("home.{k} is not a bool"));
                }
            }
        }
        for row in p["doctor"].as_array().into_iter().flatten() {
            fields(
                row,
                "doctor[]",
                &["check", "ok", "detail", "status", "hint"],
                &["check", "ok"],
            )?;
            row["check"].as_str().ok_or("doctor.check")?;
            row["ok"].as_bool().ok_or("doctor.ok")?;
            for k in ["detail", "status", "hint"] {
                opt_str(&row[k], k)?;
            }
        }
        if !p["job"].is_null() {
            let job = &p["job"];
            fields(
                job,
                "job",
                &[
                    "id",
                    "event_ids",
                    "state",
                    "review",
                    "seller",
                    "price_sats",
                    "content",
                ],
                &["id"],
            )?;
            job["id"].as_str().ok_or("job.id")?;
            for k in ["state", "review", "seller"] {
                opt_str(&job[k], k)?;
            }
            if !(job["event_ids"].is_null()
                || job["event_ids"]
                    .as_array()
                    .is_some_and(|a| a.iter().all(Value::is_string)))
            {
                return Err("job.event_ids".into());
            }
            if !(job["price_sats"].is_null() || job["price_sats"].is_u64()) {
                return Err("job.price_sats".into());
            }
        }
        if let Some(errors) = p["errors"].as_array() {
            if errors.len() > 5 {
                return Err("more than 5 errors".into());
            }
            for e in errors {
                fields(
                    e,
                    "errors[]",
                    &["id", "at", "command", "code", "message"],
                    &["id", "at", "command", "code"],
                )?;
                for k in ["id", "command", "code"] {
                    e[k].as_str().ok_or(format!("errors.{k}"))?;
                }
                e["at"].as_i64().ok_or("errors.at")?;
                opt_str(&e["message"], "errors.message")?;
            }
        }
        if !p["redactions"].is_null() {
            let all_counts = p["redactions"]
                .as_object()
                .is_some_and(|m| m.values().all(Value::is_u64));
            if !all_counts {
                return Err("redactions".into());
            }
        }
        Ok(())
    }

    #[test]
    fn the_server_rules_refuse_what_the_service_refuses() {
        let minimal = json!({"v": 1, "summary": "it broke", "client": {"version": "0.8.6"}});
        server_rules_v1(&minimal).unwrap();
        for (path, value) in [
            ("/v", json!(2)),
            ("/summary", json!(" ")),
            ("/summary", json!("é".repeat(2001))),
            ("/log_tail", json!("x")),
            ("/client/env", json!({})),
            ("/client/version", Value::Null),
        ] {
            let mut bad = minimal.clone();
            let (parent, key) = path.rsplit_once('/').unwrap();
            let target = if parent.is_empty() {
                &mut bad
            } else {
                bad.pointer_mut(parent).unwrap()
            };
            target[key] = value;
            assert!(server_rules_v1(&bad).is_err(), "{path}");
        }
        let mut six = minimal.clone();
        six["errors"] = json!(vec![
            json!({"id": "e", "at": 1, "command": "c", "code": "x"});
            6
        ]);
        assert!(server_rules_v1(&six).is_err());
    }

    #[test]
    fn a_buyer_payload_has_the_v1_shape_and_skips_doctor() {
        let home = temp_home("shape");
        let sources = FakeSources::default();
        let built = build(
            &home,
            &request(Some("award hangs; mail me at a@b.example")),
            &sources,
        )
        .unwrap();
        let p = &built.payload;
        assert_eq!(
            keys(p),
            [
                "client",
                "doctor",
                "errors",
                "home",
                "job",
                "redactions",
                "summary",
                "v"
            ]
        );
        assert_eq!(p["v"], 1);
        assert_eq!(p["summary"], "award hangs; mail me at [redacted:email]");
        assert_eq!(
            keys(&p["client"]),
            [
                "arch",
                "commit",
                "install",
                "mcp_client",
                "os",
                "surface",
                "version"
            ]
        );
        assert_eq!(p["client"]["version"], maxplayer_core::version());
        assert_eq!(p["client"]["surface"], "cli");
        assert_eq!(p["client"]["mcp_client"], Value::Null);
        assert_eq!(
            keys(&p["home"]),
            ["daemon_running", "mint", "nix", "relay", "role"]
        );
        assert_eq!(p["home"]["role"], "buyer");
        assert_eq!(p["home"]["relay"], home.config.relay_url);
        assert_eq!(p["doctor"], json!([]));
        assert_eq!(
            *sources.doctor_calls.borrow(),
            0,
            "doctor does not run for a buyer-only home"
        );
        assert_eq!(p["job"], Value::Null);
        assert_eq!(p["errors"], json!([]));
        assert_eq!(p["redactions"]["email"], 1);
        assert_eq!(
            p["redactions"].as_object().unwrap().len(),
            super::super::redact::KINDS.len()
        );
        // Nothing secret from the home reaches the payload.
        let secret = maxplayer_core::home::read_secret_key_hex(&home).unwrap();
        assert!(!p.to_string().contains(&secret));
        server_rules_v1(p).unwrap();
    }

    #[test]
    fn a_seller_home_carries_redacted_doctor_rows() {
        let mut home = temp_home("seller");
        home.config.seller = Some(maxplayer_core::home::SellerConfig {
            agent_command: vec!["claude".into()],
            rate_sats: 5,
            takes_no_payment: false,
            git_remote: "https://example.invalid/seller.git".into(),
            job_timeout_secs: None,
            agents: vec![],
            claim_open_pool: false,
            accept_open_targeted: false,
            accept_offers_only_from: vec![],
            offer_backfill_secs: maxplayer_core::home::default_offer_backfill_secs(),
            contribution_enabled: true,
            slots: 1,
            claim_award_timeout_secs: None,
            min_claim_remaining_secs: None,
        });
        let sources = FakeSources::default();
        let built = build(&home, &request(Some("x")), &sources).unwrap();
        assert_eq!(built.payload["home"]["role"], "seller");
        assert_eq!(*sources.doctor_calls.borrow(), 1);
        assert_eq!(
            built.payload["doctor"],
            json!([{"check": "relay", "ok": false, "status": "WARN", "detail": "reached ~/x slowly", "hint": "check the relay"}])
        );
        server_rules_v1(&built.payload).unwrap();
        assert_eq!(built.payload["redactions"]["path"], 1);
    }

    #[test]
    fn errors_are_the_named_one_the_last_or_the_newest_five() {
        let home = temp_home("errors");
        let redactor = Redactor::default();
        for i in 0..7 {
            ring::record(
                &home.root,
                "get_job",
                &format!("boom {i} for ops@example.com"),
                &redactor,
                100 + i,
            )
            .unwrap();
        }
        let all = ring::newest_first(&home.root);
        let sources = FakeSources::default();
        let recent = build(&home, &request(Some("x")), &sources).unwrap();
        server_rules_v1(&recent.payload).unwrap();
        assert_eq!(
            recent.payload["errors"].as_array().unwrap().len(),
            MAX_ERRORS
        );
        let ids: Vec<&str> = recent.payload["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            all.iter()
                .take(5)
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>()
        );
        // The ring redacted each message when it was recorded; the payload counts that.
        assert_eq!(recent.payload["redactions"]["email"], 5);

        let mut last = request(None);
        last.errors = ErrorChoice::Last;
        let built = build(&home, &last, &sources).unwrap();
        assert_eq!(built.payload["errors"][0]["id"], all[0].id.as_str());
        assert_eq!(built.payload["summary"], "boom_for_redacted in get_job");
        server_rules_v1(&built.payload).unwrap();
        assert_eq!(built.errors, all[..5]);

        // The named one leads (it is the report's fingerprint), then the newest others.
        let mut named = request(Some("x"));
        named.errors = ErrorChoice::Id(all[6].id.clone());
        let built = build(&home, &named, &sources).unwrap();
        assert_eq!(built.errors[0], all[6]);
        assert_eq!(built.errors[1..], all[..4]);
        named.errors = ErrorChoice::Id("err_0000000000000000".into());
        assert!(
            build(&home, &named, &sources)
                .unwrap_err()
                .contains("report errors")
        );
    }

    /// The 22 Dec 2026 report: the failed `get_job` was in the ring, but the agent named an older
    /// error. The job's own errors and the daemon's lines go along without anyone asking.
    #[test]
    fn a_report_about_a_job_brings_its_errors_and_the_daemon_log() {
        let home = temp_home("diagnostics");
        let job = "ab".repeat(32);
        let at = 1_798_000_000;
        let error = |message: &str, job_id: Option<&str>, at: u64| {
            let (never, mcp) = (ReportsAuto::Never, Surface::Mcp);
            ring::on_error_at(&home.root, never, mcp, "get_job", message, job_id, at);
        };
        error("content database failure: disk full", Some(&job), at);
        for i in 1..=8 {
            error("relay closed the socket", None, at + i * 1000);
        }
        let ring = ring::newest_first(&home.root);
        let sources = FakeSources {
            log: vec![
                "2026-12-23T04:26:40Z content database error: DiskFull in /home/alice/x".into(),
                "2026-12-23T09:00:00Z buyer: job served to ops@example.com".into(),
            ],
            ..FakeSources::default()
        };
        let mut req = request(Some("no result"));
        req.job_id = Some(job.clone());
        req.errors = ErrorChoice::Id(ring[7].id.clone());
        let built = build(&home, &req, &sources).unwrap();
        server_rules_v1(&built.payload).unwrap();
        assert_eq!(built.errors[0], ring[7], "the named one first");
        assert_eq!(
            built.errors[1].message, "content database failure: disk full",
            "then the job's"
        );
        assert_eq!(built.errors[2..], ring[..3], "then the newest");
        assert_eq!(
            built.payload["log_tail"],
            json!([
                "2026-12-23T04:26:40Z content database error: DiskFull in ~/x",
                "2026-12-23T09:00:00Z buyer: job served to [redacted:email]"
            ])
        );

        // No log on this home: no field. Nobody looks at it before it goes out: no log lines.
        let none = build(&home, &req, &FakeSources::default()).unwrap();
        assert!(none.payload.get("log_tail").is_none());
        let mut always = home.clone();
        always.config.reports.auto = ReportsAuto::Always;
        req.summary = None;
        let unseen = build(&always, &req, &sources).unwrap();
        assert!(unseen.payload.get("log_tail").is_none());
        req.summary = Some("no result".into());
        let previewed = build(&always, &req, &sources).unwrap();
        assert!(previewed.payload.get("log_tail").is_some());
    }

    #[test]
    fn the_daemon_log_keeps_what_matters_within_its_limits() {
        let job = "ab".repeat(32);
        let stamp = |at: u64| {
            let at = chrono::DateTime::from_timestamp(at as i64, 0).unwrap();
            at.format("%Y-%m-%dT%H:%M:%SZ").to_string()
        };
        let t0 = 1_798_000_000;
        let mut lines = vec![
            format!("{} buyer: awarded {job}", stamp(t0)),
            format!("{} buyer: scan started", stamp(t0 + 900)),
            format!("{} buyer: mint refused the melt", stamp(t0 + 2000)),
        ];
        // One failure that repeats, and a long quiet stretch after it.
        lines.extend((0..500).map(|i| format!("{} sweep {i} failed", stamp(t0 + 3000 + i))));
        for i in 0..500 {
            let word = ["a", "b", "c", "d", "e"][i as usize % 5];
            let tail = word.repeat(1 + i as usize / 5);
            lines.push(format!("{} pass {tail}", stamp(t0 + 4000 + i)));
        }
        let picked = select_daemon_log(&lines, &[t0 + 901], Some(&job));
        assert_eq!(
            picked[..3],
            lines[..3],
            "the job, the error's time, a failure"
        );
        let sweeps = picked.iter().filter(|l| l.contains("sweep")).count();
        assert_eq!(sweeps, 3, "a repeat does not fill the report");
        assert_eq!(picked.last(), lines.last());
        assert_eq!(picked.len(), DAEMON_LOG_LINES);
        assert!(picked.is_sorted(), "in the order they were printed");

        let long: Vec<String> = ('a'..='z')
            .flat_map(|a| ('a'..='z').map(move |b| format!("{a}{b}{}", "x".repeat(400))))
            .collect();
        let total: usize = select_daemon_log(&long, &[], None)
            .iter()
            .map(String::len)
            .sum();
        assert!(
            total <= DAEMON_LOG_BYTES && total > DAEMON_LOG_BYTES - 500,
            "{total}"
        );
        // Counted in bytes as sent, so wide characters do not pass the limit.
        let wide: Vec<String> = long
            .iter()
            .map(|l| format!("{l}{}", "é".repeat(400)))
            .collect();
        let picked = select_daemon_log(&wide, &[], None);
        let total: usize = picked
            .iter()
            .map(|l| cut(l, LOG_LINE_MAX_CHARS).len())
            .sum();
        assert!(total <= DAEMON_LOG_BYTES, "{total}");
        assert!(select_daemon_log(&[], &[1], Some(&job)).is_empty());
    }

    #[test]
    fn a_service_without_log_tail_gets_the_report_without_it() {
        struct Old(RefCell<Vec<Value>>, &'static str);
        impl Sink for Old {
            fn send(&self, payload: &Value) -> Result<String, SendError> {
                self.0.borrow_mut().push(payload.clone());
                if payload.get("log_tail").is_none() {
                    return Ok("rpt_1".into());
                }
                Err(SendError {
                    code: self.1.into(),
                    ..SendError::default()
                })
            }
        }
        let old = Old(RefCell::default(), "invalid_body");
        let with_log = json!({"v": 1, "summary": "x", "log_tail": ["a"]});
        assert_eq!(send(&old, &with_log).unwrap(), "rpt_1");
        assert_eq!(
            *old.0.borrow(),
            [with_log.clone(), json!({"v": 1, "summary": "x"})]
        );
        let limited = Old(RefCell::default(), "rate_limited");
        assert!(send(&limited, &with_log).is_err());
        assert_eq!(limited.0.borrow().len(), 1, "any other refusal is final");
    }

    #[test]
    fn nothing_to_report_without_a_summary_or_an_error() {
        let home = temp_home("empty");
        let sources = FakeSources::default();
        assert!(
            build(&home, &request(None), &sources)
                .unwrap_err()
                .starts_with("Nothing to report")
        );
        let mut last = request(None);
        last.errors = ErrorChoice::Last;
        assert!(
            build(&home, &last, &sources)
                .unwrap_err()
                .contains("error ring is empty")
        );
        assert!(build(&home, &request(Some("  ")), &sources).is_err());
    }

    #[test]
    fn job_content_is_null_unless_asked_for() {
        let home = temp_home("job");
        let sources = FakeSources::default();
        let mut req = request(Some("x"));
        req.job_id = Some("a".repeat(64));
        let job = build(&home, &req, &sources).unwrap().payload["job"].clone();
        assert_eq!(
            keys(&job),
            [
                "content",
                "event_ids",
                "id",
                "price_sats",
                "review",
                "seller",
                "state"
            ]
        );
        assert_eq!(job["content"], Value::Null);
        assert_eq!(job["state"], "open");
        assert_eq!(job["price_sats"], 21);
        req.include_job_content = true;
        let built = build(&home, &req, &sources).unwrap();
        server_rules_v1(&built.payload).unwrap();
        assert_eq!(built.payload["job"]["content"], "task:\nwrite a haiku");
    }

    #[test]
    fn job_from_view_reads_ids_state_review_seller_and_price() {
        let (offer, award, claim, result, seller) = (
            "1".repeat(64),
            "2".repeat(64),
            "3".repeat(64),
            "4".repeat(64),
            "5".repeat(64),
        );
        let view = json!({
            "offer": {"event_id": offer, "task": "t", "output": "o", "amount_sats": 100, "seller_pubkey": null},
            "claims": [{"claim_id": claim}, {"claim_id": "not-hex"}],
            "results": [{"result_id": result, "inline_answer": "42"}],
            "awarded": {"award_event_id": award, "seller_pubkey": seller, "amount_sats": 90},
            "review_status": {seller.clone(): "pending"},
            "settlement": {"state": "settling"},
        });
        let job = job_from_view("j", &view, true);
        assert_eq!(job["event_ids"], json!([offer, award, claim, result]));
        assert_eq!(job["state"], "settling");
        assert_eq!(job["review"], "pending");
        assert_eq!(job["seller"], seller.as_str());
        assert_eq!(job["price_sats"], 90);
        assert_eq!(job["content"], "task:\nt\n\noutput:\no\n\ndelivery:\n42");
        assert_eq!(job_from_view("j", &json!({}), false)["state"], "unknown");
        assert_eq!(
            job_from_view(
                "j",
                &json!({"offer": {"event_id": offer}, "claims": [{}]}),
                false
            )["state"],
            "claimed"
        );
    }

    #[test]
    fn an_oversized_payload_is_cut_to_fit() {
        let home = temp_home("fit");
        let mut sources = FakeSources::default();
        sources.job["offer"]["task"] = json!("y".repeat(40_000));
        sources.job["results"] = json!([{"inline_answer": "z".repeat(40_000)}]);
        let mut req = request(Some(&"s".repeat(10_000)));
        req.job_id = Some("a".repeat(64));
        req.include_job_content = true;
        let built = build(&home, &req, &sources).unwrap();
        let len = serde_json::to_vec(&built.payload).unwrap().len();
        assert!(len <= MAX_BODY_BYTES, "{len}");
        assert_eq!(
            built.payload["summary"].as_str().unwrap().chars().count(),
            SUMMARY_MAX_CHARS
        );
        server_rules_v1(&built.payload).unwrap();
        let mut huge =
            json!({"summary": "s".repeat(200_000), "job": null, "doctor": [], "errors": []});
        assert!(fit(&mut huge).is_ok());
        let mut hopeless = json!({"summary": "s", "other": "x".repeat(MAX_BODY_BYTES)});
        assert!(fit(&mut hopeless).is_err());
    }

    #[test]
    fn install_kind_reads_the_binary_path() {
        assert_eq!(
            install_kind(Path::new("/nix/store/abc-maxplayer/bin/maxplayer"), false),
            "nix"
        );
        assert_eq!(
            install_kind(
                Path::new("/usr/lib/node_modules/maxplayer/bin/maxplayer"),
                true
            ),
            "npm"
        );
        assert_eq!(
            install_kind(Path::new("/usr/local/bin/maxplayer"), true),
            "docker"
        );
        assert_eq!(
            install_kind(Path::new("/home/a/.local/bin/maxplayer"), false),
            "binary"
        );
    }

    #[test]
    fn always_skips_the_prompt_only_for_error_ring_reports() {
        let mut req = request(None);
        assert!(req.may_send_without_asking(ReportsAuto::Always));
        assert!(!req.may_send_without_asking(ReportsAuto::Ask));
        assert!(!req.may_send_without_asking(ReportsAuto::Never));
        req.include_job_content = true;
        assert!(!req.may_send_without_asking(ReportsAuto::Always));
        assert!(!request(Some("x")).may_send_without_asking(ReportsAuto::Always));
    }
}
