//! Automatic error reports from the seller daemon (docs/specs/maxplayer-report.md §12).
//!
//! With `[reports] send_on_error = true` (and not `auto = "never"`), `maxplayer seller serve`
//! starts one background thread ([`start`]) that reads the triggers the seller node queues
//! (`maxplayer_core::auto_report`) and, for each one:
//!
//! 1. records it in the error ring as `command = "serve"` with the trigger's code (§12.2);
//! 2. applies the per-home limits (§12.4): one report per fingerprint per 24 h (repeats only bump a
//!    counter that the next report carries as `(+N similar since <time>)`), at most
//!    [`REPORTS_PER_DAY`] per day. Kept in `<home>/auto-reports.json`, next to the hint state;
//! 3. builds the §12.3 payload with the same builder and redactor as `maxplayer report`: generated
//!    summary, `surface = "daemon"`, the seller's view of the job with `content: null`, the ring
//!    entry, and the `log_tail` from the in-memory `opline!` buffer;
//! 4. sends it with the same signed `POST /account/report`, with the §12.4 fallbacks: a 429 waits
//!    for `Retry-After` once, a `400 invalid_body` to a body with `log_tail` is retried once without
//!    it (and no more log lines are sent until restart), a `403 not_linked` stops automatic reports
//!    until restart.
//!
//! All of it runs off the job path: the node only ever does a non-blocking push.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use maxplayer_core::auto_report::{AutoReports, Trigger, code};
use maxplayer_core::home::MaxplayerHome;
use maxplayer_core::opline;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::payload::{self, Sink, Sources};
use super::ring;

/// `<home>/auto-reports.json`: what the daemon sent, when, and the repeats since.
pub const STATE_FILE: &str = "auto-reports.json";
/// One report per fingerprint in this window (spec §12.4).
pub const DEDUPE_SECS: u64 = 86_400;
/// At most this many automatic reports per home in any 24 hours (spec §12.4).
pub const REPORTS_PER_DAY: usize = 10;
const DAY_SECS: u64 = 86_400;
/// A repeat count no report picked up is forgotten after this long.
const SIMILAR_KEEP_SECS: u64 = 7 * DAY_SECS;
/// Lines printed before the trigger that go along, whatever they name (spec §12.3).
pub const CONTEXT_LINES: usize = 50;
/// The longest `Retry-After` the sender thread sleeps through. A longer one (the daily limit answers
/// 86400) is not slept through: automatic reports pause until then instead, and the report is dropped.
const MAX_RETRY_WAIT_SECS: u64 = 600;
/// The wait when a 429 names none.
const DEFAULT_RETRY_WAIT_SECS: u64 = 60;
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
const DOCTOR_TIMEOUT: Duration = Duration::from_secs(30);

/// The ring `command` of every automatic report (spec §12.2).
pub const COMMAND: &str = "serve";

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn utc(at: u64) -> String {
    chrono::DateTime::from_timestamp(i64::try_from(at).unwrap_or(0), 0)
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| at.to_string())
}

/// Spec §12.3: every buffered line that names the job, plus the [`CONTEXT_LINES`] lines up to the
/// trigger's mark, in the order they were printed and each once. Raw: the payload builder redacts
/// and cuts them.
pub fn select_log_tail(lines: &[(u64, String)], mark: u64, job_id: Option<&str>) -> Vec<String> {
    let up_to_mark = lines.iter().filter(|(seq, _)| *seq <= mark).count();
    let context_from = lines
        .iter()
        .filter(|(seq, _)| *seq <= mark)
        .nth(up_to_mark.saturating_sub(CONTEXT_LINES))
        .map(|(seq, _)| *seq)
        .unwrap_or(u64::MAX);
    let job_id = job_id.filter(|id| !id.is_empty());
    lines
        .iter()
        .filter(|(seq, line)| {
            (*seq >= context_from && *seq <= mark) || job_id.is_some_and(|id| line.contains(id))
        })
        .map(|(_, line)| line.clone())
        .collect()
}

/// Repeats of one fingerprint inside its dedupe window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Similar {
    count: u64,
    /// The first repeat (unix seconds).
    since: u64,
}

/// `<home>/auto-reports.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// fingerprint → when its last report was sent.
    sent: BTreeMap<String, u64>,
    /// fingerprint → repeats not reported yet.
    similar: BTreeMap<String, Similar>,
    /// When each send of the last 24 hours was attempted (the daily cap).
    attempts: Vec<u64>,
}

/// What the limits allow for one trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Gate {
    /// Send, with the `(+N similar since <time>)` suffix when repeats were held back.
    Send(Option<String>),
    /// Same fingerprint reported less than 24 h ago: counted, not sent.
    Duplicate,
    /// [`REPORTS_PER_DAY`] already went out today: counted, not sent.
    Capped,
}

impl State {
    fn load(root: &Path) -> Self {
        std::fs::read_to_string(root.join(STATE_FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self, root: &Path) {
        if let Ok(text) = serde_json::to_string(self)
            && let Err(error) = ring::write_private(&root.join(STATE_FILE), &text)
        {
            opline!("seller node auto report: {STATE_FILE} not written ({error})");
        }
    }

    fn prune(&mut self, now: u64) {
        self.sent
            .retain(|_, at| now.saturating_sub(*at) < DEDUPE_SECS);
        self.attempts
            .retain(|at| now.saturating_sub(*at) < DAY_SECS);
        self.similar
            .retain(|_, s| now.saturating_sub(s.since) < SIMILAR_KEEP_SECS);
    }

    fn count_similar(&mut self, fingerprint: &str, now: u64) {
        let entry = self
            .similar
            .entry(fingerprint.to_owned())
            .or_insert(Similar {
                count: 0,
                since: now,
            });
        entry.count += 1;
    }

    /// The limits for `fingerprint` now (call [`Self::prune`] first).
    fn gate(&mut self, fingerprint: &str, now: u64) -> Gate {
        if self.sent.contains_key(fingerprint) {
            self.count_similar(fingerprint, now);
            return Gate::Duplicate;
        }
        if self.attempts.len() >= REPORTS_PER_DAY {
            self.count_similar(fingerprint, now);
            return Gate::Capped;
        }
        Gate::Send(
            self.similar
                .get(fingerprint)
                .map(|s| format!(" (+{} similar since {})", s.count, utc(s.since))),
        )
    }
}

/// What one trigger came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Sent; the report id.
    Sent(String),
    Duplicate,
    Capped,
    /// Automatic reports are off until restart (`403 not_linked`).
    Stopped,
    /// Paused after a long `Retry-After`.
    Paused,
    /// Not sent: the error code.
    Failed(String),
    /// The error ring could not be written; nothing else was done.
    NotRecorded,
}

/// The sender's memory for this run of the daemon.
pub struct AutoSender {
    /// `false` after the service refused a body with `log_tail` (spec §12.4).
    log_tail: bool,
    /// `true` after `403 not_linked`.
    stopped: bool,
    /// No sends before this (unix seconds), after a `Retry-After` too long to sleep through.
    paused_until: u64,
    sleep: Box<dyn Fn(Duration) + Send>,
}

impl Default for AutoSender {
    fn default() -> Self {
        Self::with_sleep(Box::new(std::thread::sleep))
    }
}

impl AutoSender {
    pub fn with_sleep(sleep: Box<dyn Fn(Duration) + Send>) -> Self {
        Self {
            log_tail: true,
            stopped: false,
            paused_until: 0,
            sleep,
        }
    }

    /// Record, limit, build and send one trigger. `lines` is the memory tail, `job` the seller's
    /// view of the job (or null).
    #[allow(clippy::too_many_arguments)]
    pub fn handle(
        &mut self,
        home: &MaxplayerHome,
        trigger: &Trigger,
        sources: &dyn Sources,
        sink: &dyn Sink,
        lines: &[(u64, String)],
        job: Value,
        now: u64,
    ) -> Outcome {
        let root = &home.root;
        let redactor = sources.redactor();
        let mut entry = match ring::record_coded(
            root,
            COMMAND,
            &trigger.code,
            &trigger.message,
            &redactor,
            trigger.at,
        ) {
            Ok(entry) => entry,
            Err(error) => {
                opline!(
                    "seller node auto report skipped: error ring not written ({error}) code={}",
                    trigger.code
                );
                return Outcome::NotRecorded;
            }
        };
        if self.stopped {
            return Outcome::Stopped;
        }
        if now < self.paused_until {
            opline_verbose(&format!(
                "seller node auto report not sent: paused until {} ({})",
                utc(self.paused_until),
                entry.id
            ));
            return Outcome::Paused;
        }
        let fingerprint = entry.fingerprint();
        let mut state = State::load(root);
        state.prune(now);
        match state.gate(&fingerprint, now) {
            Gate::Duplicate => {
                state.save(root);
                opline_verbose(&format!(
                    "seller node auto report not sent: {} was reported in the last 24 h ({})",
                    entry.code, entry.id
                ));
                return Outcome::Duplicate;
            }
            Gate::Capped => {
                state.save(root);
                opline_verbose(&format!(
                    "seller node auto report not sent: {REPORTS_PER_DAY} already sent today ({})",
                    entry.id
                ));
                return Outcome::Capped;
            }
            Gate::Send(suffix) => {
                if let Some(suffix) = suffix {
                    entry.message.push_str(&suffix);
                }
            }
        }
        // Counted before sending, so a crash mid-send cannot lift the cap.
        state.attempts.push(now);
        state.save(root);

        let summary = match &trigger.job_id {
            Some(id) => format!("seller daemon: {} on job {id}", trigger.code),
            None => format!("seller daemon: {}", trigger.code),
        };
        let log_tail = self
            .log_tail
            .then(|| select_log_tail(lines, trigger.log_mark, trigger.job_id.as_deref()));
        let built = match payload::build_daemon(home, &summary, &entry, job, log_tail, sources) {
            Ok(built) => built,
            Err(message) => {
                opline!(
                    "seller node auto report not built ({}): {message}",
                    entry.id
                );
                return Outcome::Failed("invalid_report".to_owned());
            }
        };
        let outcome = self.send(built.payload, sink, now);
        if let Outcome::Sent(id) = &outcome {
            let mut state = State::load(root);
            state.prune(now);
            state.sent.insert(fingerprint.clone(), now);
            state.similar.remove(&fingerprint);
            state.save(root);
            ring::mark_reported(root, &built.errors, now);
            opline!(
                "seller node auto report sent: {id} ({}{})",
                trigger.code,
                trigger
                    .job_id
                    .as_deref()
                    .map(|j| format!(" job_id={j}"))
                    .unwrap_or_default()
            );
        }
        outcome
    }

    /// Send with the §12.4 fallbacks.
    fn send(&mut self, mut payload: Value, sink: &dyn Sink, now: u64) -> Outcome {
        let mut waited = false;
        let mut retried_without_tail = false;
        loop {
            let error = match sink.send(&payload) {
                Ok(id) => return Outcome::Sent(id),
                Err(error) => error,
            };
            match error.code.as_str() {
                "not_linked" => {
                    self.stopped = true;
                    opline!(
                        "seller node auto reports stopped until restart: this seller key is not \
                         linked to an account. Run `maxplayer account link` (with this home's \
                         --home) and restart the seller."
                    );
                    return Outcome::Stopped;
                }
                "invalid_body" if payload.get("log_tail").is_some() && !retried_without_tail => {
                    retried_without_tail = true;
                    self.log_tail = false;
                    if let Some(map) = payload.as_object_mut() {
                        map.remove("log_tail");
                    }
                    opline!(
                        "seller node auto report: the report service refused the body with log \
                         lines (invalid_body); sending it without them, and sending no log lines \
                         until this seller restarts"
                    );
                }
                "rate_limited" if !waited => {
                    waited = true;
                    let wait = error.retry_after_secs.unwrap_or(DEFAULT_RETRY_WAIT_SECS);
                    if wait > MAX_RETRY_WAIT_SECS {
                        self.paused_until = now.saturating_add(wait);
                        opline!(
                            "seller node auto report not sent: rate limited; automatic reports \
                             pause until {}",
                            utc(self.paused_until)
                        );
                        return Outcome::Failed(error.code);
                    }
                    (self.sleep)(Duration::from_secs(wait));
                }
                _ => {
                    opline!(
                        "seller node auto report not sent ({}): {}",
                        error.code,
                        error.message
                    );
                    return Outcome::Failed(error.code);
                }
            }
        }
    }
}

fn opline_verbose(line: &str) {
    maxplayer_core::opline_verbose!("{line}");
}

/// The seller's view of `job_id` (spec §12.3 `job`): its id, state (with the reason code the buyer
/// saw), this seat's pubkey and the price, read from the seller store read-only. `content` is
/// always null: no prompt, no delivery.
pub fn seller_job(home: &MaxplayerHome, job_id: &str, reason_code: Option<&str>) -> Value {
    use maxplayer_core::seller_node::store::SellerStore;
    let db = home.root.join(maxplayer_core::seller_node::STATE_DB_FILE);
    let (state, price) = match SellerStore::open_read_only(&db) {
        Ok(store) => (
            store
                .job_state(job_id)
                .ok()
                .flatten()
                // The stored spelling is the variant name in lower case (store.rs `as_str`,
                // which is private to the store module).
                .map(|state| format!("{state:?}").to_lowercase()),
            store
                .offer_row(job_id)
                .ok()
                .flatten()
                .filter(|offer| offer.unit == "sat")
                .map(|offer| offer.amount_sats),
        ),
        Err(_) => (None, None),
    };
    let state = match (state, reason_code) {
        (Some(state), Some(code)) => format!("{state} ({code})"),
        (Some(state), None) => state,
        (None, Some(code)) => format!("unknown ({code})"),
        (None, None) => "unknown".to_owned(),
    };
    let hex64 = job_id.len() == 64 && job_id.chars().all(|c| c.is_ascii_hexdigit());
    json!({
        "id": job_id,
        "event_ids": if hex64 { vec![job_id] } else { Vec::new() },
        "state": state,
        "review": null,
        "seller": maxplayer_core::home::public_key_hex(home).ok(),
        "price_sats": price,
        "content": null,
    })
}

/// Start the background sender for `home` when `[reports] send_on_error` is on (and not
/// `auto = "never"`). Returns the handle to give the seller node, or `None` when off.
pub fn start(home: &MaxplayerHome) -> Option<AutoReports> {
    if !home.config.reports.sends_on_error() {
        return None;
    }
    maxplayer_core::oplog::start_buffer();
    let (reports, mut rx) = AutoReports::channel();
    let thread_home = home.clone();
    let spawned = std::thread::Builder::new()
        .name("maxplayer-auto-reports".to_owned())
        .spawn(move || {
            let mut sender = AutoSender::default();
            let sources = payload::LiveSources {
                doctor_timeout: DOCTOR_TIMEOUT,
            };
            while let Some(trigger) = rx.blocking_recv() {
                let sink = payload::RegistrationSink {
                    home: &thread_home,
                    timeout: SEND_TIMEOUT,
                };
                let job = trigger
                    .job_id
                    .as_deref()
                    .map(|id| seller_job(&thread_home, id, trigger.reason_code.as_deref()))
                    .unwrap_or(Value::Null);
                let lines = maxplayer_core::oplog::buffered();
                sender.handle(
                    &thread_home,
                    &trigger,
                    &sources,
                    &sink,
                    &lines,
                    job,
                    now_unix(),
                );
            }
        });
    if let Err(error) = spawned {
        opline!("seller node auto reports not started: {error}");
        return None;
    }
    install_panic_hook(reports.clone());
    opline!(
        "seller node auto reports on: job failures and daemon errors go to the maxplayer team \
         (redacted error, job ids and state, recent log lines; never job content). Turn off: \
         maxplayer report auto off"
    );
    Some(reports)
}

/// A panic in any daemon task becomes a [`code::DAEMON_PANIC`] trigger (spec §12.2 trigger 2), after
/// the usual panic message is printed.
fn install_panic_hook(reports: AutoReports) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        let what = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a non-text panic".to_owned());
        let at = info
            .location()
            .map(|l| format!(" at {}:{}", l.file(), l.line()))
            .unwrap_or_default();
        reports.push(Trigger::now(
            code::DAEMON_PANIC,
            format!("a seller daemon task panicked{at}: {what}"),
            None,
        ));
    }));
}

#[cfg(test)]
mod tests {
    use super::super::payload::tests::{FakeSources, server_rules_v1, temp_home};
    use super::super::payload::{MAX_BODY_BYTES, SendError};
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    /// Answers from a script (then `Ok`), recording every body it was given.
    #[derive(Default)]
    struct ScriptedSink {
        answers: RefCell<VecDeque<Result<String, SendError>>>,
        sent: RefCell<Vec<Value>>,
    }

    impl ScriptedSink {
        fn answering(answers: Vec<Result<String, SendError>>) -> Self {
            Self {
                answers: RefCell::new(answers.into()),
                ..Default::default()
            }
        }
    }

    impl Sink for ScriptedSink {
        fn send(&self, payload: &Value) -> Result<String, SendError> {
            self.sent.borrow_mut().push(payload.clone());
            self.answers
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Ok(format!("rpt_{}", self.sent.borrow().len())))
        }
    }

    fn refused(code: &str, retry_after_secs: Option<u64>) -> Result<String, SendError> {
        Err(SendError {
            code: code.to_owned(),
            message: format!("refused: {code}"),
            retry_after_secs,
        })
    }

    fn sender() -> (AutoSender, Arc<Mutex<Vec<Duration>>>) {
        let slept = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&slept);
        (
            AutoSender::with_sleep(Box::new(move |d| record.lock().unwrap().push(d))),
            slept,
        )
    }

    fn trigger(code: &str, job: Option<&str>, at: u64) -> Trigger {
        Trigger {
            code: code.to_owned(),
            message: format!("{code} happened; token nsec1{}", "q".repeat(58)),
            job_id: job.map(str::to_owned),
            reason_code: Some("execution_failed".to_owned()),
            at,
            log_mark: 3,
        }
    }

    fn lines(n: u64) -> Vec<(u64, String)> {
        (1..=n).map(|i| (i, format!("line {i}"))).collect()
    }

    const T0: u64 = 1_797_577_200;

    #[test]
    fn the_log_tail_is_the_jobs_lines_plus_fifty_before_the_trigger_in_order() {
        let job = "a".repeat(64);
        let mut buffer: Vec<(u64, String)> = (1..=200)
            .map(|i| (i, format!("2026-12-21T00:00:00Z line {i}")))
            .collect();
        buffer[4].1 = format!("seller node offer job_id={job} claimed"); // seq 5
        buffer[149].1 = format!("seller node execute job_id={job}"); // seq 150 (inside the context)
        buffer[179].1 = format!("seller node feedback offer={job}"); // seq 180, after the mark
        let tail = select_log_tail(&buffer, 160, Some(&job));
        // seq 5, then 111..=160 (50 lines, which include 150 once), then 180.
        assert_eq!(tail.len(), 1 + 50 + 1, "{tail:?}");
        assert!(tail[0].contains("claimed"));
        assert_eq!(tail[1], "2026-12-21T00:00:00Z line 111");
        assert_eq!(tail[50], "2026-12-21T00:00:00Z line 160");
        assert!(tail[51].contains("feedback offer="));
        assert_eq!(tail.iter().filter(|l| l.contains("execute")).count(), 1);
        // Without a job: only the context.
        assert_eq!(select_log_tail(&buffer, 160, None).len(), 50);
        // Fewer lines than the context, and a mark past the buffer.
        assert_eq!(select_log_tail(&lines(3), 99, None).len(), 3);
        assert!(select_log_tail(&[], 5, Some(&job)).is_empty());
        // An empty job id names nothing.
        assert_eq!(select_log_tail(&lines(3), 0, Some("")).len(), 0);
    }

    #[test]
    fn a_daemon_report_has_the_section_12_shape_and_limits() {
        let home = temp_home("auto-shape");
        let job = "b".repeat(64);
        let (mut sender, _) = sender();
        let sink = ScriptedSink::default();
        // 300 lines, each long and with a secret in the middle.
        let buffer: Vec<(u64, String)> = (1..=300)
            .map(|i| {
                (
                    i,
                    format!(
                        "line {i} job_id={job} from /home/alice/work key nsec1{} {}",
                        "z".repeat(58),
                        "é".repeat(400)
                    ),
                )
            })
            .collect();
        let mut t = trigger("execution_failed", Some(&job), T0);
        t.log_mark = 300;
        let view = json!({"id": job, "event_ids": [job], "state": "failed (execution_failed)",
            "review": null, "seller": "c".repeat(64), "price_sats": 21, "content": "leaked?"});
        let outcome = sender.handle(&home, &t, &FakeSources::default(), &sink, &buffer, view, T0);
        assert_eq!(outcome, Outcome::Sent("rpt_1".to_owned()));
        let sent = sink.sent.borrow();
        let p = &sent[0];
        server_rules_v1(p).unwrap();
        assert_eq!(
            p["summary"],
            format!("seller daemon: execution_failed on job {job}")
        );
        assert_eq!(p["client"]["surface"], "daemon");
        assert_eq!(p["job"]["content"], Value::Null);
        assert_eq!(p["job"]["state"], "failed (execution_failed)");
        let errors = p["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0]["command"], "serve");
        assert_eq!(errors[0]["code"], "execution_failed");
        assert!(
            errors[0]["message"]
                .as_str()
                .unwrap()
                .contains("[redacted:nsec]")
        );
        let tail: Vec<&str> = p["log_tail"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_str().unwrap())
            .collect();
        assert!(!tail.is_empty() && tail.len() <= payload::LOG_TAIL_MAX_LINES);
        assert!(tail.iter().map(|l| l.len()).sum::<usize>() <= payload::LOG_TAIL_MAX_BYTES);
        assert!(
            tail.iter()
                .all(|l| l.chars().count() <= payload::LOG_LINE_MAX_CHARS)
        );
        assert!(
            tail.iter()
                .all(|l| !l.contains("nsec1") && l.contains("~/work"))
        );
        // The newest lines are the ones kept.
        assert!(
            tail.last().unwrap().starts_with("line 300 "),
            "{:?}",
            tail.last()
        );
        let numbers: Vec<u64> = tail
            .iter()
            .map(|l| l.split(' ').nth(1).unwrap().parse().unwrap())
            .collect();
        assert!(numbers.windows(2).all(|w| w[0] < w[1]), "in order");
        assert!(p["redactions"]["nsec"].as_u64().unwrap() >= 1);
        assert!(serde_json::to_vec(p).unwrap().len() <= MAX_BODY_BYTES);
        // The ring has the entry, under `serve`, marked reported.
        let ring = ring::newest_first(&home.root);
        assert_eq!(ring[0].command, "serve");
        assert_eq!(ring[0].code, "execution_failed");
        assert_eq!(ring[0].id, errors[0]["id"].as_str().unwrap());
    }

    #[test]
    fn an_oversized_body_drops_the_oldest_log_lines_first() {
        let lines: Vec<Value> = (0..200)
            .map(|i| Value::String(format!("{i:03} {}", "x".repeat(496))))
            .collect();
        let mut p = json!({
            "v": 1, "summary": "s", "client": {"version": "1"},
            "errors": [{"id": "e1", "message": "first"}, {"id": "e2", "message": "older"}],
            "doctor": [{"check": "c", "detail": "d".repeat(30_000)}],
            "log_tail": lines,
        });
        payload::fit(&mut p).unwrap();
        assert!(serde_json::to_vec(&p).unwrap().len() <= MAX_BODY_BYTES);
        let tail = p["log_tail"].as_array().unwrap();
        assert!(tail.len() < 200 && !tail.is_empty());
        assert!(tail.last().unwrap().as_str().unwrap().starts_with("199 "));
        // Dropping log lines was enough: both errors and the doctor detail are untouched.
        assert_eq!(p["errors"].as_array().unwrap().len(), 2);
        assert_eq!(p["doctor"][0]["detail"].as_str().unwrap().len(), 30_000);
        // With no log lines left to drop, the errors beyond the first go next.
        let mut p = json!({
            "v": 1, "summary": "s", "log_tail": [],
            "errors": [{"id": "e1"}, {"id": "e2", "message": "m".repeat(MAX_BODY_BYTES)}],
        });
        payload::fit(&mut p).unwrap();
        assert_eq!(p["errors"].as_array().unwrap().len(), 1);
        assert_eq!(p["errors"][0]["id"], "e1");
    }

    #[test]
    fn limit_log_tail_cuts_lines_then_drops_the_oldest() {
        let mut lines: Vec<Value> = (0..250).map(|i| json!(format!("{i} short"))).collect();
        payload::limit_log_tail(&mut lines);
        assert_eq!(lines.len(), payload::LOG_TAIL_MAX_LINES);
        assert_eq!(lines[0], "50 short");
        let mut long: Vec<Value> = (0..100)
            .map(|i| json!(format!("{i} {}", "y".repeat(900))))
            .collect();
        payload::limit_log_tail(&mut long);
        assert!(
            long.iter()
                .all(|l| l.as_str().unwrap().chars().count() == payload::LOG_LINE_MAX_CHARS)
        );
        let total: usize = long.iter().map(|l| l.as_str().unwrap().len()).sum();
        assert!(total <= payload::LOG_TAIL_MAX_BYTES, "{total}");
        assert_eq!(
            long.len(),
            payload::LOG_TAIL_MAX_BYTES / payload::LOG_LINE_MAX_CHARS
        );
        assert!(long.last().unwrap().as_str().unwrap().starts_with("99 "));
    }

    #[test]
    fn one_report_per_fingerprint_per_day_with_a_similar_count() {
        let home = temp_home("auto-dedupe");
        let (mut sender, _) = sender();
        let sink = ScriptedSink::default();
        let sources = FakeSources::default();
        let send = |sender: &mut AutoSender, at: u64| {
            sender.handle(
                &home,
                &trigger("delivery_failed", None, at),
                &sources,
                &sink,
                &[],
                Value::Null,
                at,
            )
        };
        assert!(matches!(send(&mut sender, T0), Outcome::Sent(_)));
        assert_eq!(send(&mut sender, T0 + 60), Outcome::Duplicate);
        assert_eq!(send(&mut sender, T0 + 120), Outcome::Duplicate);
        assert_eq!(sink.sent.borrow().len(), 1);
        // A different code is a different fingerprint.
        assert!(matches!(
            sender.handle(
                &home,
                &trigger("no_sentinel", None, T0 + 130),
                &sources,
                &sink,
                &[],
                Value::Null,
                T0 + 130
            ),
            Outcome::Sent(_)
        ));
        // After 24 h the next one goes, carrying the two repeats.
        assert!(matches!(
            send(&mut sender, T0 + DEDUPE_SECS + 1),
            Outcome::Sent(_)
        ));
        let sent = sink.sent.borrow();
        let message = sent[2]["errors"][0]["message"].as_str().unwrap();
        assert!(
            message.ends_with(&format!(" (+2 similar since {})", utc(T0 + 60))),
            "{message}"
        );
        drop(sent);
        // And the count starts over.
        assert_eq!(send(&mut sender, T0 + DEDUPE_SECS + 2), Outcome::Duplicate);
        // Every trigger is in the ring, sent or not.
        assert_eq!(ring::load(&home.root).len(), 6);
    }

    #[test]
    fn at_most_ten_reports_a_day() {
        let home = temp_home("auto-cap");
        let (mut sender, _) = sender();
        let sink = ScriptedSink::default();
        let sources = FakeSources::default();
        for n in 0..REPORTS_PER_DAY as u64 {
            let t = trigger(&format!("code_{n}"), None, T0 + n);
            assert!(matches!(
                sender.handle(&home, &t, &sources, &sink, &[], Value::Null, T0 + n),
                Outcome::Sent(_)
            ));
        }
        let t = trigger("code_new", None, T0 + 20);
        assert_eq!(
            sender.handle(&home, &t, &sources, &sink, &[], Value::Null, T0 + 20),
            Outcome::Capped
        );
        assert_eq!(sink.sent.borrow().len(), REPORTS_PER_DAY);
        // A day after the first, a slot is free again, and the held-back one counts as similar.
        let later = T0 + DAY_SECS;
        let t = trigger("code_new", None, later);
        assert!(matches!(
            sender.handle(&home, &t, &sources, &sink, &[], Value::Null, later),
            Outcome::Sent(_)
        ));
        let sent = sink.sent.borrow();
        assert!(
            sent.last().unwrap()["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains("(+1 similar since")
        );
    }

    #[test]
    fn invalid_body_with_a_log_tail_retries_once_without_it_and_stops_sending_it() {
        let home = temp_home("auto-400");
        let (mut sender, _) = sender();
        let sources = FakeSources::default();
        let sink = ScriptedSink::answering(vec![refused("invalid_body", None)]);
        let outcome = sender.handle(
            &home,
            &trigger("execution_failed", None, T0),
            &sources,
            &sink,
            &lines(5),
            Value::Null,
            T0,
        );
        assert_eq!(outcome, Outcome::Sent("rpt_2".to_owned()));
        {
            let sent = sink.sent.borrow();
            assert_eq!(sent.len(), 2);
            assert!(sent[0].get("log_tail").is_some());
            assert!(sent[1].get("log_tail").is_none());
        }
        // Later reports carry no log lines at all.
        sender.handle(
            &home,
            &trigger("no_sentinel", None, T0 + 1),
            &sources,
            &sink,
            &lines(5),
            Value::Null,
            T0 + 1,
        );
        assert!(sink.sent.borrow()[2].get("log_tail").is_none());
        // A second invalid_body on a body without log_tail is not retried.
        let sink = ScriptedSink::answering(vec![refused("invalid_body", None)]);
        let outcome = sender.handle(
            &home,
            &trigger("delivery_failed", None, T0 + 2),
            &sources,
            &sink,
            &lines(5),
            Value::Null,
            T0 + 2,
        );
        assert_eq!(outcome, Outcome::Failed("invalid_body".to_owned()));
        assert_eq!(sink.sent.borrow().len(), 1);
    }

    #[test]
    fn a_429_waits_for_retry_after_once_then_drops() {
        let home = temp_home("auto-429");
        let sources = FakeSources::default();
        let (mut sender, slept) = sender();
        let sink = ScriptedSink::answering(vec![refused("rate_limited", Some(42))]);
        let outcome = sender.handle(
            &home,
            &trigger("execution_failed", None, T0),
            &sources,
            &sink,
            &[],
            Value::Null,
            T0,
        );
        assert!(matches!(outcome, Outcome::Sent(_)));
        assert_eq!(*slept.lock().unwrap(), vec![Duration::from_secs(42)]);

        let sink = ScriptedSink::answering(vec![
            refused("rate_limited", Some(5)),
            refused("rate_limited", Some(5)),
        ]);
        let outcome = sender.handle(
            &home,
            &trigger("no_sentinel", None, T0 + 1),
            &sources,
            &sink,
            &[],
            Value::Null,
            T0 + 1,
        );
        assert_eq!(outcome, Outcome::Failed("rate_limited".to_owned()));
        assert_eq!(sink.sent.borrow().len(), 2, "one retry only");

        // A daily refusal is not slept through: reports pause until it ends.
        let sink = ScriptedSink::answering(vec![refused("rate_limited", Some(86_400))]);
        let outcome = sender.handle(
            &home,
            &trigger("delivery_failed", None, T0 + 2),
            &sources,
            &sink,
            &[],
            Value::Null,
            T0 + 2,
        );
        assert_eq!(outcome, Outcome::Failed("rate_limited".to_owned()));
        assert_eq!(slept.lock().unwrap().len(), 2);
        let outcome = sender.handle(
            &home,
            &trigger("review_blocked", None, T0 + 3),
            &sources,
            &sink,
            &[],
            Value::Null,
            T0 + 3,
        );
        assert_eq!(outcome, Outcome::Paused);
        assert_eq!(sink.sent.borrow().len(), 1);
    }

    #[test]
    fn not_linked_stops_automatic_reports_until_restart() {
        let home = temp_home("auto-403");
        let sources = FakeSources::default();
        let (mut sender, _) = sender();
        let sink = ScriptedSink::answering(vec![refused("not_linked", None)]);
        let outcome = sender.handle(
            &home,
            &trigger("execution_failed", None, T0),
            &sources,
            &sink,
            &[],
            Value::Null,
            T0,
        );
        assert_eq!(outcome, Outcome::Stopped);
        let outcome = sender.handle(
            &home,
            &trigger("no_sentinel", None, T0 + 1),
            &sources,
            &sink,
            &[],
            Value::Null,
            T0 + 1,
        );
        assert_eq!(outcome, Outcome::Stopped);
        assert_eq!(sink.sent.borrow().len(), 1);
        // The ring still records it, so `maxplayer report errors` shows it.
        assert_eq!(ring::load(&home.root).len(), 2);
        // A fresh sender (a restart) sends again.
        let (mut restarted, _) = super::tests::sender();
        let outcome = restarted.handle(
            &home,
            &trigger("no_sentinel", None, T0 + 2),
            &sources,
            &sink,
            &[],
            Value::Null,
            T0 + 2,
        );
        assert!(matches!(outcome, Outcome::Sent(_)));
    }

    #[test]
    fn other_errors_are_logged_and_dropped_without_retry() {
        let home = temp_home("auto-503");
        let sources = FakeSources::default();
        let (mut sender, slept) = sender();
        let sink = ScriptedSink::answering(vec![refused("reports_disabled", None)]);
        let outcome = sender.handle(
            &home,
            &trigger("execution_failed", None, T0),
            &sources,
            &sink,
            &[],
            Value::Null,
            T0,
        );
        assert_eq!(outcome, Outcome::Failed("reports_disabled".to_owned()));
        assert_eq!(sink.sent.borrow().len(), 1);
        assert!(slept.lock().unwrap().is_empty());
        // Not counted as sent: the same fingerprint may go next time.
        let outcome = sender.handle(
            &home,
            &trigger("execution_failed", None, T0 + 5),
            &sources,
            &sink,
            &[],
            Value::Null,
            T0 + 5,
        );
        assert!(matches!(outcome, Outcome::Sent(_)));
    }

    #[test]
    fn the_seller_job_view_has_no_content_and_reads_a_missing_store_as_unknown() {
        let home = temp_home("auto-job");
        let job = "d".repeat(64);
        let view = seller_job(&home, &job, Some("execution_failed"));
        assert_eq!(view["id"], job.as_str());
        assert_eq!(view["event_ids"], json!([job]));
        assert_eq!(view["state"], "unknown (execution_failed)");
        assert_eq!(view["content"], Value::Null);
        assert_eq!(
            view["seller"],
            maxplayer_core::home::public_key_hex(&home)
                .unwrap()
                .as_str()
        );
        assert_eq!(seller_job(&home, "x", None)["event_ids"], json!([]));
    }
}
