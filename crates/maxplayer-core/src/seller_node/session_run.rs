//! Session jobs on the seller run loop (docs/specs/session-jobs.md §5–§8): follow-up ingest and
//! admission, the resumed turn (slot wait, holder check, fresh credential preparation,
//! `docker start -a -i`, the follow-up review overlapped with the start, then `prompt.json` or
//! `abort`), per-turn results, parking, close and seller-restart recovery.
//!
//! Inert while `[sessions] enabled = false`: no follow-up is subscribed to (the award filter adds
//! kind 3412 only when enabled), admitted, recovered or run, and turn 1 is never parked because
//! no claim carries `["session","1"]`.
use super::*;
use crate::delivery_orchestrator as orch;
use crate::seller_exec::{DockerCli as _, RealDockerCli};
use crate::seller_node::session_gc;
use crate::seller_node::store::{Offer, SessionRecord, SessionTurnRecord};
use crate::session::{self, FollowUpStatus, SessionState, TurnState, TurnStatus};
use crate::{opline, opline_verbose};

const SESSION_EXPIRED_FEEDBACK: &str =
    "the seller's parked session for this job has expired; post a new job to continue";
const AT_CAPACITY_TURN_FEEDBACK: &str = "seller is at capacity and could not start this turn before its deadline; nothing was charged \
     and the session stays parked — send the turn again";
pub(super) const REVIEW_REFUSED_FEEDBACK: &str =
    "the seller's review refused this follow-up; nothing was run or charged";
/// The follow-up review never answered (relay down, reviewer unreachable, timeout) and no retry fit
/// before the turn's deadline. Not a refusal: the buyer may send the turn again.
pub(super) const REVIEW_UNAVAILABLE_FEEDBACK: &str =
    "the seller could not get this follow-up reviewed before its deadline; nothing was run or charged";
/// The error recorded when a follow-up review attempt is cut off at the turn's deadline margin.
const FOLLOWUP_REVIEW_DEADLINE_TIMEOUT: &str =
    "review: timeout (no answer before the follow-up deadline)";
/// The error recorded when a follow-up review passed too close to the turn's usable deadline to
/// run. An availability error, so the clock (not a refusal) decides the turn's fate.
const FOLLOWUP_REVIEW_PASSED_TOO_LATE: &str =
    "review: timeout (passed too close to the follow-up deadline to run)";
/// #1349: sizes follow in parentheses; never buyer text.
const TURN_TOO_LARGE_FEEDBACK: &str = "this follow-up is too large for the seller's private review even without earlier \
     history; nothing was run or charged — send a shorter turn, or close the session and post a new job";
/// Bound on private follow-ups waiting for their encrypted message.
const PENDING_FOLLOWUPS_CAP: usize = 256;
/// Poll interval while a follow-up waits for the previous turn's payment (§8.3).
pub(super) const PAYMENT_WAIT_POLL: Duration = Duration::from_secs(5);

/// Per-runner session bookkeeping. The store is the durable half; this is only what must not be
/// repeated within one process (a second task for the same follow-up).
#[derive(Default)]
pub(super) struct SessionRuntime {
    in_flight: Mutex<std::collections::HashSet<String>>,
    /// Private follow-ups whose encrypted message has not arrived yet; re-driven on the tick.
    pending: Mutex<HashMap<String, nostr_sdk::Event>>,
}

impl SessionRuntime {
    /// #1299: turn tasks started and not yet returned. Counted from `spawn_turn`'s insert, which
    /// runs BEFORE the task is spawned, so a drain never sees a just-admitted turn as idle (a turn
    /// holds no slot until `run_turn` acquires one).
    pub(super) fn in_flight_turns(&self) -> usize {
        self.in_flight.lock().expect("session state").len()
    }

    #[cfg(test)]
    pub(super) fn insert_in_flight_for_test(&self, fid: &str) {
        self.in_flight.lock().expect("session state").insert(fid.to_owned());
    }
}

/// The host's verdict on a follow-up (§6.1 step 3).
pub(super) enum Release {
    Prompt(orch::SessionPrompt),
    /// Withheld: the turn fails with this (its buyer text chosen where it was built).
    Abort(TurnFailure),
    /// A drain stopped the review: the container is told to stop, nothing ran, and the turn row is
    /// left for the restarted seller's `recover_sessions`.
    Defer,
}

/// Hands the review verdict to the container exactly once: `prompt.json` after a passed review,
/// `abort` otherwise. Until the verdict arrives nothing is written, so the buyer's text cannot
/// reach the container before its review passed (failure test 5).
pub(super) struct ReleaseGate {
    rx: Option<tokio::sync::oneshot::Receiver<Release>>,
    pub(super) verdict: Option<Release>,
}

impl ReleaseGate {
    pub(super) fn new(rx: tokio::sync::oneshot::Receiver<Release>) -> Self {
        Self {
            rx: Some(rx),
            verdict: None,
        }
    }

    pub(super) async fn poll(&mut self, io_dir: &std::path::Path, nonce: &str, job_id: &str) {
        let Some(rx) = self.rx.as_mut() else {
            return;
        };
        let verdict = match rx.try_recv() {
            Ok(verdict) => verdict,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return,
            Err(_) => Release::Abort(
                (
                    ReasonCode::ExecutionFailed,
                    "the review task ended without a verdict".to_owned(),
                )
                    .into(),
            ),
        };
        self.rx = None;
        let verdict = match verdict {
            Release::Prompt(prompt) => match orch::write_session_prompt(io_dir, &prompt) {
                Ok(()) => Release::Prompt(prompt),
                Err(error) => {
                    let _ = orch::write_session_abort(io_dir, nonce);
                    Release::Abort(
                        (
                            ReasonCode::ExecutionFailed,
                            format!("prompt hand-off failed ({error})"),
                        )
                            .into(),
                    )
                }
            },
            other => {
                if let Err(error) = orch::write_session_abort(io_dir, nonce) {
                    opline!("seller node session job_id={job_id}: abort hand-off failed ({error})");
                }
                other
            }
        };
        match &verdict {
            Release::Prompt(_) => {
                opline!("seller node session job_id={job_id}: follow-up released after review")
            }
            Release::Abort(failure) => {
                opline!(
                    "seller node session job_id={job_id}: follow-up withheld ({})",
                    failure.detail
                )
            }
            Release::Defer => {
                opline!("seller node session job_id={job_id}: follow-up deferred (draining)")
            }
        }
        self.verdict = Some(verdict);
    }
}

/// Buyer-facing reason for a follow-up whose reply ran past [`INLINE_ANSWER_MAX_BYTES`]: the agent
/// replied, the reply is not deliverable cut, and the session is still open for a shorter one. The
/// number is pinned to the constant by a test.
const TURN_REPLY_TOO_LONG_FEEDBACK: &str = "seller's agent replied but the reply was longer than the \
    4076-byte inline limit, so it was not delivered (a cut reply is never sent); the session stays \
    open: ask for a shorter reply, or for the answer written to a file";

/// The same for a HOOK seat's follow-up: a hook delivers inline or not at all (files its agent writes
/// are never delivered, protocol §6.4), so it does not suggest a file.
const HOOK_TURN_REPLY_TOO_LONG_FEEDBACK: &str = "seller's agent replied but the reply was longer \
    than the 4076-byte inline limit, so it was not delivered (a cut reply is never sent); the session \
    stays open: ask for a shorter reply";

/// Buyer-facing reason for a private follow-up whose reply fits the inline limit but, with the
/// offer's task and the turn's result tags, not the buyer's delivery review: nothing is published
/// that the buyer could not review, and the session is still open for a shorter reply.
const TURN_REPLY_TOO_LARGE_TO_REVIEW_FEEDBACK: &str = "seller's agent replied, but the reply and \
    this task together are too large for the delivery review, so it was not delivered; the session \
    stays open: ask for a shorter reply";

/// A failed turn: its reason code, a log-only `detail`, and the static text the buyer reads.
///
/// The buyer text is carried as a value, chosen where the failure is built, never recovered from
/// `detail` afterwards: a detail can hold container-written text (an outcome's `detail`), and no
/// such string may pick what the buyer reads (#1426 review r2 M1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TurnFailure {
    code: ReasonCode,
    detail: String,
    feedback: &'static str,
    /// Words passed on to the buyer after `feedback`, never in place of it: a hook's own
    /// `cannot_deliver` reason (cleaned and capped by [`crate::hook::buyer_reason`], quoted as the hook's)
    /// or the size of an over-long hook answer.
    said: Option<String>,
}

impl From<(ReasonCode, String)> for TurnFailure {
    /// Every ordinary failure: the code's own text.
    fn from((code, detail): (ReasonCode, String)) -> Self {
        Self {
            code,
            detail,
            feedback: feedback_text(code),
            said: None,
        }
    }
}

impl TurnFailure {
    /// The same failure as a hook seat reports it: an over-long reply suggests no file.
    fn on_hook_seat(mut self) -> Self {
        if self.feedback == TURN_REPLY_TOO_LONG_FEEDBACK {
            self.feedback = HOOK_TURN_REPLY_TOO_LONG_FEEDBACK;
        }
        self
    }
}

/// The one constructor of an over-long-reply failure (#1426 review H2).
fn reply_too_long() -> TurnFailure {
    TurnFailure {
        code: ReasonCode::DeliveryFailed,
        detail: format!("reply over the {INLINE_ANSWER_MAX_BYTES}-byte inline limit"),
        feedback: TURN_REPLY_TOO_LONG_FEEDBACK,
        said: None,
    }
}

/// A hook follow-up the hook declined (`cannot_deliver`): the buyer reads the static text and,
/// after it, the hook's own reason, cleaned and capped.
fn hook_declined(reason: &str) -> TurnFailure {
    TurnFailure {
        said: crate::hook::buyer_reason(reason).map(|r| format!("the seller's hook said: {r}")),
        ..TurnFailure::from((
            ReasonCode::DeliveryFailed,
            format!("hook declined to deliver ({reason})"),
        ))
    }
}

/// Feedback reason and text for a failed turn. Never fails the JOB row: turn 1 stays delivered.
///
/// `status` and `inline_allowed` are what the follow-up inline arm (`resume_turn`) decides with:
/// a reply the container cut is over-long only if, whole, that arm would have delivered it.
fn turn_failure(
    failure: ContainerDeliveryFailure,
    status: TurnStatus,
    inline_allowed: bool,
) -> TurnFailure {
    use ContainerDeliveryFailure as F;
    match failure {
        // A deliverable reply the container cut is an over-long reply, not a dead harness: the
        // same `delivery_failed` the one-shot path reports (`container_no_sentinel_feedback`).
        // Every session inline shape counts — a marked answer, a NEEDS-INPUT question, an
        // out-of-time partial reply (`session_delivery_content`) — and the cut keeps each shape's
        // lead (the marker is first; an out-of-time reply only needs to be non-empty).
        F::NoSentinel {
            detail,
            last_agent_message,
            message_truncated,
            outcome_authentic,
            from_scratch,
            out_of_time,
            ..
        } => {
            let cut_reply = message_truncated
                && outcome_authentic
                && from_scratch
                && inline_allowed
                && last_agent_message
                    .as_deref()
                    .is_some_and(|m| session::session_delivery_content(false, status, m).is_some());
            if cut_reply {
                reply_too_long()
            } else if out_of_time {
                TurnFailure {
                    feedback: OUT_OF_TIME_FEEDBACK,
                    ..(ReasonCode::NoSentinel, detail).into()
                }
            } else {
                (ReasonCode::NoSentinel, detail).into()
            }
        }
        F::Delivery(detail) => (ReasonCode::DeliveryFailed, detail).into(),
        F::Setup(detail) | F::Snapshot(detail) | F::Timeout(detail) => {
            (ReasonCode::ExecutionFailed, detail).into()
        }
        F::Agent(error) => (ReasonCode::ExecutionFailed, error.to_string()).into(),
    }
}

fn feedback_text(code: ReasonCode) -> &'static str {
    match code {
        ReasonCode::NoSentinel => NO_SENTINEL_FEEDBACK,
        ReasonCode::DeliveryFailed => DELIVERY_FAILURE_FEEDBACK,
        ReasonCode::AtCapacity => AT_CAPACITY_TURN_FEEDBACK,
        ReasonCode::SessionExpired => SESSION_EXPIRED_FEEDBACK,
        ReasonCode::TurnTooLarge => TURN_TOO_LARGE_FEEDBACK,
        _ => EXEC_FAILURE_FEEDBACK,
    }
}

/// Codes that answer a follow-up nothing was attempted for and that do not count against the seller
/// (protocol-v1 §7.1 table): `refusal`, everything else keeps `error`.
fn refusal_status(code: ReasonCode) -> Option<&'static str> {
    matches!(code, ReasonCode::SessionExpired | ReasonCode::TurnTooLarge).then_some("refusal")
}

fn setup<E: std::fmt::Display>(error: E) -> (ReasonCode, String) {
    (ReasonCode::ExecutionFailed, error.to_string())
}

/// The one constructor of a `turn_too_large` failure (#1349): sizes only, never buyer text.
fn too_large(needed: usize, limit: usize) -> (ReasonCode, String) {
    (
        ReasonCode::TurnTooLarge,
        format!("needs {needed} sealed bytes; limit {limit}"),
    )
}

/// The detail a failure may show the buyer: only a `turn_too_large` whose detail has exactly the
/// digits-only shape [`too_large`] builds. Every other detail is log-only, so a future error string
/// returned under this code cannot reach the buyer.
fn buyer_sizes(code: ReasonCode, detail: &str) -> Option<&str> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if code != ReasonCode::TurnTooLarge {
        return None;
    }
    let (needed, limit) = detail
        .strip_prefix("needs ")?
        .split_once(" sealed bytes; limit ")?;
    (digits(needed) && digits(limit)).then_some(detail)
}

/// The failure a follow-up turn reports when its review did not pass. The buyer reads a static text
/// chosen here (never the raw error, which stays in the log-only `detail`): a refusal says so; an
/// availability failure that no retry fixed in time says the review could not be reached.
fn followup_review_failure(reason: &str) -> TurnFailure {
    let feedback = if crate::review::state::terminal(reason) {
        REVIEW_REFUSED_FEEDBACK
    } else {
        REVIEW_UNAVAILABLE_FEEDBACK
    };
    TurnFailure {
        code: ReasonCode::ExecutionFailed,
        detail: format!("follow-up review did not pass: {reason}"),
        feedback,
        said: None,
    }
}

/// The text of a turn's buyer feedback: the static `text`, then what the seller passes on
/// (`said`), then the sizes of a `turn_too_large` and the follow-up id.
fn turn_feedback_reason(text: &str, said: Option<&str>, sizes: Option<&str>, fid: &str) -> String {
    let text = match said {
        Some(said) => format!("{text}; {said}"),
        None => text.to_owned(),
    };
    match sizes {
        Some(sizes) => format!("{text} ({sizes}; follow-up {fid})"),
        None => format!("{text} (follow-up {fid})"),
    }
}

/// How a follow-up's pre-run review ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FollowupReview {
    /// Passed, or no review applies: the turn runs.
    Passed,
    /// Refused, or failed on availability with no retry fitting before the turn's usable deadline.
    Failed(String),
    /// A drain stopped it. Nothing ran; the turn row is left for the restarted seller.
    Drained,
}

/// A follow-up's pre-run review, retried on availability errors by turn 1's rule (#1448,
/// `pre_run_review_next`): a refusal ends it at once; a timeout, a relay that is not connected yet
/// (a host that just woke) or an unreachable reviewer is asked again with backoff while
/// `usable_deadline` leaves [`PRE_RUN_REVIEW_DEADLINE_MARGIN_SECS`]. Each attempt is cut off at that
/// margin, and a pass that lands inside it is a timeout, not a pass (as turn 1). `usable_deadline`
/// is the last moment the turn can still use its time: the container's wrap-up, or the hook's
/// publish cutoff, never the raw turn deadline. A drain, before an attempt, during one or during a
/// backoff, ends it as `Drained`. `record` sees every finished attempt (the live review status).
async fn followup_review_with_retry<F, Fut>(
    job_id: &str,
    fid: &str,
    usable_deadline: u64,
    drain: &shutdown::DrainSignal,
    now: impl Fn() -> i64,
    mut record: impl FnMut(&Result<Option<String>, String>),
    mut attempt_once: F,
) -> FollowupReview
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<String>, String>>,
{
    let deadline = i64::try_from(usable_deadline).ok();
    let mut attempt: u32 = 0;
    loop {
        if drain.is_requested() {
            return FollowupReview::Drained;
        }
        let one = async {
            match pre_run_review_budget(now(), deadline) {
                Ok(None) => attempt_once().await,
                Ok(Some(budget)) => match tokio::time::timeout(budget, attempt_once()).await {
                    Ok(result) => result,
                    Err(_) => Err(FOLLOWUP_REVIEW_DEADLINE_TIMEOUT.to_owned()),
                },
                Err(()) => Err(FOLLOWUP_REVIEW_DEADLINE_TIMEOUT.to_owned()),
            }
        };
        // A drain also ends an attempt in flight: nothing has run, and a dropped request is
        // harmless (a verdict is content-addressed; the restarted seller asks again).
        let result = tokio::select! {
            biased;
            () = drained(drain) => return FollowupReview::Drained,
            result = one => result,
        };
        // One clock reading decides both a late pass and the retry below.
        let at = now();
        let result = match result {
            Ok(_) if pre_run_review_passed_too_late(at, deadline) => {
                Err(FOLLOWUP_REVIEW_PASSED_TOO_LATE.to_owned())
            }
            other => other,
        };
        record(&result);
        let error = match result {
            // A drain requested within the last poll interval has not woken `drained` yet; it
            // still wins over a pass, as in turn 1, so no turn starts while the seller drains.
            Ok(_) if drain.is_requested() => return FollowupReview::Drained,
            Ok(_) => return FollowupReview::Passed,
            Err(error) => error,
        };
        match pre_run_review_next(&error, at, deadline, attempt) {
            // A drain that raced this error ends the review here, without logging a retry that
            // will never happen.
            PreRunReview::RetryIn(_) if drain.is_requested() => return FollowupReview::Drained,
            PreRunReview::RetryIn(wait) => {
                opline!(
                    "seller node session job_id={job_id}: follow-up {fid} review blocked: {error}; retrying in {}s (attempt {})",
                    wait.as_secs(),
                    attempt.saturating_add(1)
                );
                if !wait_unless_drained(drain, wait).await {
                    return FollowupReview::Drained;
                }
                attempt = attempt.saturating_add(1);
            }
            PreRunReview::Fail(why) => {
                opline!(
                    "seller node session job_id={job_id}: follow-up {fid} review blocked: {error}; withholding the turn ({why})"
                );
                return FollowupReview::Failed(error);
            }
        }
    }
}

/// Resolves once a drain is requested (polled every [`PRE_RUN_REVIEW_DRAIN_POLL`]); never otherwise.
async fn drained(drain: &shutdown::DrainSignal) {
    while !drain.is_requested() {
        tokio::time::sleep(PRE_RUN_REVIEW_DRAIN_POLL).await;
    }
}

/// A follow-up withheld before any review attempt (its request cannot be built, or the review
/// config is unreadable): written to the review status like a failed attempt, so
/// `maxplayer review status <fid>` agrees with the operator log.
fn withheld_without_review(
    job_id: &str,
    fid: &str,
    record: impl FnOnce(&Result<Option<String>, String>),
    reason: String,
) -> FollowupReview {
    opline!(
        "seller node session job_id={job_id}: follow-up {fid} review blocked: {reason}; withholding the turn"
    );
    let result = Err(reason);
    record(&result);
    let Err(reason) = result else { unreachable!() };
    FollowupReview::Failed(reason)
}

/// Sleep `wait`, waking every [`PRE_RUN_REVIEW_DRAIN_POLL`] for a drain. `false` = drain requested.
async fn wait_unless_drained(drain: &shutdown::DrainSignal, wait: Duration) -> bool {
    tokio::select! {
        biased;
        () = drained(drain) => false,
        () = tokio::time::sleep(wait) => !drain.is_requested(),
    }
}

/// Whether a hook turn can still start (hook-agents §8.3): its answer must be due no earlier than
/// the publish margin from now, the same cutoff the hook call itself gets.
fn hook_turn_can_start(now_unix: u64, deadline_unix: u64) -> bool {
    deadline_unix > now_unix.saturating_add(crate::hook::PUBLISH_MARGIN_SECS)
}

fn now_secs() -> u64 {
    now_unix().max(0) as u64
}

impl SellerNodeRunner {
    fn sessions_enabled(&self) -> bool {
        self.node.home().config.sessions.enabled()
    }

    /// A kind-3412 FOLLOW-UP (§2.1, §6.1 step 1): parse, admit, and either close the session or
    /// record the turn and start its task. Anything not admitted is ignored: nothing starts,
    /// nothing is published (failure test 1).
    pub(super) async fn on_followup(self: &Arc<Self>, event: &nostr_sdk::Event) {
        if !self.sessions_enabled() {
            return;
        }
        let fid = event.id.to_hex();
        let draft = event_to_draft(event);
        let followup = match session::parse_followup(&draft) {
            Ok(followup) => followup,
            Err(error) => {
                opline!("seller node follow-up ignore id={fid}: {error}");
                return;
            }
        };
        let job_id = followup.offer_id.clone();
        let store = self.node.store();
        match store.claim_advertised_session(&job_id) {
            Ok(true) => {}
            Ok(false) => {
                opline_verbose!(
                    "seller node follow-up ignore id={fid}: job {job_id} is not a session job of this seat"
                );
                return;
            }
            Err(error) => {
                opline!("seller node follow-up ignore id={fid}: claim read failed ({error})");
                return;
            }
        }
        let Ok(Some(award_buyer)) = store.job_award_buyer(&job_id) else {
            opline!("seller node follow-up ignore id={fid}: job {job_id} has no award of ours");
            return;
        };
        let record = match store.session(&job_id) {
            Ok(Some(record)) => record,
            // No record: turn 1 did not park (old orchestrator, inline turn on a non-session
            // path) or GC already removed it. Answer as an ended session.
            Ok(None) => SessionRecord {
                job_id: job_id.clone(),
                buyer_pubkey: award_buyer.clone(),
                container: String::new(),
                holder: None,
                holder_started_at: None,
                image_id: String::new(),
                orchestrator_version: String::new(),
                acp_session_id: None,
                harness: String::new(),
                model: None,
                turn: 1,
                last_turn_at: 0,
                disk_bytes: 0,
                state: SessionState::Expired,
                proxy_host: None,
                base_oid: None,
                holder_egress_dev: None,
                holder_classifier: None,
                holder_proxy_ports: None,
                kind: crate::session::SessionKind::Container,
            },
            Err(error) => {
                opline!("seller node follow-up ignore id={fid}: session read failed ({error})");
                return;
            }
        };
        let author = event.pubkey.to_hex();
        if let Err(why) = session::admit_followup(
            &followup,
            &author,
            &award_buyer,
            &self.seller_pubkey.to_hex(),
            &job_id,
            record.turn,
            record.state.is_live(),
        ) {
            if why == session::Ignore::SessionEnded {
                // Routine after a session closes (relay replays): counted, not printed.
                super::QuietTally::bump(&self.quiet.ended_followups);
                opline_verbose!("seller node follow-up ignore id={fid} job_id={job_id}: {why:?}");
            } else {
                opline!("seller node follow-up ignore id={fid} job_id={job_id}: {why:?}");
            }
            // An ended session answers each follow-up for a turn it never reached once, ever
            // (#1203). The marker is written only after the refusal is out (or, private, durably
            // queued), so a failed publish is retried by the next replay instead of silencing it.
            if why == session::Ignore::SessionEnded
                && followup.status == FollowUpStatus::Turn
                && let Some(turn) = followup.turn.filter(|turn| *turn > record.turn)
            {
                match store.ended_refusal_due(&fid, &job_id, turn) {
                    Ok(true) => {
                        if self
                            .turn_feedback(&job_id, &award_buyer, &fid, ReasonCode::SessionExpired)
                            .await
                            && let Err(error) = store.mark_ended_refusal(&fid, &job_id, now_secs())
                        {
                            opline!(
                                "seller node follow-up id={fid}: refusal marker write failed ({error})"
                            );
                        }
                    }
                    Ok(false) => {}
                    Err(error) => {
                        opline!("seller node follow-up id={fid}: refusal check failed ({error})")
                    }
                }
            }
            return;
        }
        if followup.status == FollowUpStatus::Close {
            self.close_session(record).await;
            return;
        }
        let text = if crate::seller_node::privacy::is_private(&draft) {
            match self.resolve_private_followup(event, &job_id) {
                Ok(text) => Some(text),
                Err(error) => {
                    opline!("seller node follow-up pending id={fid}: {error}");
                    let mut pending = self.session_rt.pending.lock().expect("session state");
                    if pending.len() < PENDING_FOLLOWUPS_CAP {
                        pending.insert(fid, event.clone());
                    }
                    return;
                }
            }
        } else {
            followup.text.clone()
        };
        let Some(text) = text.filter(|text| !text.trim().is_empty()) else {
            opline!("seller node follow-up ignore id={fid}: no message");
            return;
        };
        let (turn, deadline) = (
            followup.turn.unwrap_or_default(),
            followup.deadline_unix.unwrap_or_default(),
        );
        if let Err(error) = store.record_turn(
            &fid,
            &job_id,
            turn,
            deadline,
            TurnState::Received,
            now_secs(),
        ) {
            opline!("seller node follow-up ignore id={fid}: turn write failed ({error})");
            return;
        }
        // Another follow-up already holds this turn number: this one never runs.
        if !matches!(store.turn(&fid), Ok(Some(_))) {
            opline!(
                "seller node follow-up ignore id={fid}: turn {turn} of {job_id} is already taken"
            );
            return;
        }
        if let Err(error) = store.set_turn_text(&fid, &text) {
            opline!("seller node follow-up id={fid}: message write failed ({error})");
            return;
        }
        // #1299: a draining node starts no new turn, but it journals the turn first. The `received`
        // row (with its text) is what `recover_sessions` re-drives at the next boot, so the restarted
        // seller runs it without depending on relay history depth (an open-pool award REQ pages at
        // the relay's limit). It is not spawned, so it does not hold the drain. `close` above is
        // still honoured.
        if self.drain.is_requested() {
            opline!(
                "seller node follow-up deferred id={fid} job_id={job_id} turn={turn}: draining; journaled for the restarted seller"
            );
            return;
        }
        opline!("seller node follow-up admitted id={fid} job_id={job_id} turn={turn}");
        self.spawn_turn(fid);
    }

    /// The encrypted message of a private follow-up, authenticated against the job's signed
    /// offer/claim/award chain.
    fn resolve_private_followup(
        &self,
        event: &nostr_sdk::Event,
        job_id: &str,
    ) -> crate::private_content::Result<String> {
        use crate::private_content as pc;
        let (mut ctx, offer) = crate::seller_node::privacy::known(
            self.node.home(),
            &self.seller_pubkey.to_hex(),
            job_id,
        )?
        .ok_or(pc::Error("private offer context unavailable"))?;
        let (claim, award) = ctx
            .store
            .selection(job_id)?
            .ok_or(pc::Error("private selection missing"))?;
        let content =
            ctx.accept_content(event, &offer, Some(&claim), Some(&award), None, now_secs())?;
        if content.body().kind != pc::ContentType::FollowUp {
            return Err(pc::Error("follow-up carries another content type"));
        }
        Ok(content.body().text.clone())
    }

    /// Re-drive private follow-ups whose message was not available yet (drain tick).
    pub(super) async fn redrive_followups(self: &Arc<Self>) {
        if !self.sessions_enabled() {
            return;
        }
        let pending: Vec<_> = self
            .session_rt
            .pending
            .lock()
            .expect("session state")
            .drain()
            .map(|(_, event)| event)
            .collect();
        for event in pending {
            self.on_followup(&event).await;
        }
    }

    /// A free job's turn is settled by the buyer's ACCEPT of its result (§8.3).
    pub(super) fn on_turn_accept(&self, event: &nostr_sdk::Event, job_id: &str) {
        if !self.sessions_enabled() {
            return;
        }
        let Some(result_id) = event.tags.iter().find_map(|tag| {
            let fields = tag.as_slice();
            (fields.first().map(String::as_str) == Some("e")
                && fields.get(3).map(String::as_str) == Some("reply"))
            .then(|| fields.get(1).cloned())
            .flatten()
        }) else {
            return;
        };
        let store = self.node.store();
        let Ok(Some(turn)) = store.turn_by_result(&result_id) else {
            return;
        };
        let free =
            matches!(store.offer_row(job_id), Ok(Some(offer)) if offer.payment_mode.is_free());
        if turn.job_id == job_id && free && turn.state == TurnState::Delivered {
            match store.set_turn_state(&turn.followup_id, TurnState::Paid, None, None, now_secs()) {
                Ok(()) => opline!(
                    "seller node session job_id={job_id}: turn {} accepted (free)",
                    turn.turn
                ),
                Err(error) => {
                    opline!("seller node session job_id={job_id}: accept write failed ({error})")
                }
            }
        }
    }

    fn spawn_turn(self: &Arc<Self>, fid: String) {
        if !self
            .session_rt
            .in_flight
            .lock()
            .expect("session state")
            .insert(fid.clone())
        {
            return;
        }
        let runner = Arc::clone(self);
        tokio::task::spawn_local(async move {
            runner.run_turn(&fid).await;
            runner
                .session_rt
                .in_flight
                .lock()
                .expect("session state")
                .remove(&fid);
        });
    }

    /// `close` from the buyer (§5.5): end now, or at the next park when a turn is running.
    pub(super) async fn close_session(&self, record: SessionRecord) {
        let job_id = record.job_id.clone();
        if record.state == SessionState::Running {
            match self.node.store().request_session_close(&job_id) {
                Ok(()) => opline!(
                    "seller node session job_id={job_id}: close requested; ends when the running turn parks"
                ),
                Err(error) => {
                    opline!("seller node session job_id={job_id}: close write failed ({error})")
                }
            }
            return;
        }
        self.end_session_now(record, SessionState::Closed).await;
    }

    async fn end_session_now(&self, record: SessionRecord, state: SessionState) {
        let store = self.node.store().clone();
        let paths = session_gc::SessionPaths::for_job(&self.node.home().root, &record.job_id);
        let job_id = record.job_id.clone();
        let hook = record.kind == session::SessionKind::Hook;
        let ended = tokio::task::spawn_blocking(move || {
            session_gc::end_session(
                &mut RealDockerCli,
                &store,
                &record,
                &paths,
                state,
                now_secs(),
            )
        })
        .await;
        match &ended {
            Ok(Ok(errors)) if errors.is_empty() => {
                opline!(
                    "seller node session job_id={job_id}: ended ({})",
                    state.as_str()
                )
            }
            Ok(Ok(errors)) => opline!(
                "seller node session job_id={job_id}: ended ({}) with removal errors: {}",
                state.as_str(),
                errors.join("; ")
            ),
            Ok(Err(error)) => opline!("seller node session job_id={job_id}: end failed ({error})"),
            Err(error) => opline!("seller node session job_id={job_id}: end task failed ({error})"),
        }
        // hook-agents §5.3: the session's hook hears `close` once, after its directory is gone,
        // and only from the ender that won the parked → ended step. An end that kept the directory
        // (a still-journaled group, a failed removal) sends none: `close` is best effort, and the
        // adapter must not be told the session is gone while a call may still run in it.
        if hook && matches!(&ended, Ok(Ok(errors)) if errors.is_empty()) {
            self.send_hook_close(&job_id);
        }
    }

    /// Whether it went out (see [`SellerNodeRunner::publish_buyer_feedback`]).
    async fn turn_feedback(&self, job_id: &str, buyer: &str, fid: &str, code: ReasonCode) -> bool {
        self.turn_feedback_with(job_id, buyer, fid, code, feedback_text(code), None, None)
            .await
    }

    /// `text`: a static buyer-facing reason (`feedback_text` / `TurnFailure::feedback`). `said`:
    /// `TurnFailure::said`, appended after it. `sizes`: a seller-computed, buyer-text-free detail
    /// appended for `turn_too_large` (#1349).
    #[allow(clippy::too_many_arguments)]
    async fn turn_feedback_with(
        &self,
        job_id: &str,
        buyer: &str,
        fid: &str,
        code: ReasonCode,
        text: &'static str,
        said: Option<&str>,
        sizes: Option<&str>,
    ) -> bool {
        // The follow-up id makes each turn's encrypted feedback a distinct content intent.
        let reason = turn_feedback_reason(text, said, sizes, fid);
        let status = refusal_status(code);
        self.publish_buyer_feedback_tagged(
            job_id,
            buyer,
            code,
            &reason,
            None,
            status,
            vec![gateway::TagSpec::new(["e", fid, "", "reply"])],
        )
        .await
    }

    /// One follow-up end to end: §8.3 payment gate, slot, §4 start margin, §5.5 holder gate, the
    /// resumed container, then park. A turn that does not deliver is `refused` and unpaid; the
    /// session stays parked and the buyer may send that turn again.
    pub(super) async fn run_turn(&self, fid: &str) {
        let store = self.node.store();
        let (turn, offer) = loop {
            let turn = match store.turn(fid) {
                Ok(Some(turn)) => turn,
                _ => return,
            };
            if !matches!(
                turn.state,
                TurnState::Received
                    | TurnState::WaitingPayment
                    | TurnState::Reviewing
                    | TurnState::Running
            ) {
                return;
            }
            let Ok(Some(offer)) = store.offer_row(&turn.job_id) else {
                opline!("seller node session follow-up {fid}: offer facts missing");
                return;
            };
            let settled = store
                .turn_settled(&turn.job_id, turn.turn - 1, offer.payment_mode.is_free())
                .unwrap_or(false);
            match session::payment_gate(settled, now_secs(), turn.deadline_unix) {
                session::PaymentGate::Run => break (turn, offer),
                session::PaymentGate::Wait => {
                    if turn.state != TurnState::WaitingPayment {
                        let _ = store.set_turn_state(
                            fid,
                            TurnState::WaitingPayment,
                            None,
                            None,
                            now_secs(),
                        );
                        opline!(
                            "seller node session job_id={}: turn {} waits for turn {} to be paid",
                            turn.job_id,
                            turn.turn,
                            turn.turn - 1
                        );
                    }
                    // #1299: a draining node does not wait out an unpaid previous turn (up to the
                    // turn deadline). The row stays `waiting_payment`, which `unfinished_turns`
                    // includes, so the restarted seller's `recover_sessions` re-drives it.
                    if self.drain.is_requested() {
                        opline!(
                            "seller node session job_id={}: turn {} left waiting for payment; draining, the restarted seller resumes it",
                            turn.job_id,
                            turn.turn
                        );
                        return;
                    }
                    tokio::time::sleep(PAYMENT_WAIT_POLL).await;
                }
                session::PaymentGate::DropExpired => {
                    let _ = store.set_turn_state(fid, TurnState::Refused, None, None, now_secs());
                    opline!(
                        "seller node session job_id={}: turn {} dropped uncharged (previous turn unpaid past the deadline)",
                        turn.job_id,
                        turn.turn
                    );
                    return;
                }
            }
        };
        let job_id = turn.job_id.clone();
        let buyer = offer.buyer_pubkey.clone();
        // §6.2: a follow-up WAITS for a slot; new offers only try.
        let _slot = self.slots.acquire_unreserved().await;
        let wrap_up = self.node.home().config.sessions.wrap_up_secs;
        // hook-agents §8.3: a hook turn needs the publish margin only; the container margins are
        // about starting a container and wrapping it up.
        let hook_session = matches!(
            store.session(&job_id),
            Ok(Some(record)) if record.kind == session::SessionKind::Hook
        );
        let can_start = if hook_session {
            hook_turn_can_start(now_secs(), turn.deadline_unix)
        } else {
            session::turn_can_start(now_secs(), turn.deadline_unix, wrap_up)
        };
        if !can_start {
            let _ = store.set_turn_state(fid, TurnState::Refused, None, None, now_secs());
            self.turn_feedback(&job_id, &buyer, fid, ReasonCode::AtCapacity)
                .await;
            return;
        }
        let record = match store.session(&job_id) {
            Ok(Some(record)) if record.state == SessionState::Parked => record,
            _ => {
                let _ = store.set_turn_state(fid, TurnState::Refused, None, None, now_secs());
                self.turn_feedback(&job_id, &buyer, fid, ReasonCode::SessionExpired)
                    .await;
                return;
            }
        };
        // hook-agents §8.2: a hook session has no container, holder or orchestrator to check.
        if record.kind == session::SessionKind::Hook {
            // `parked → running` as one compare-and-set: an ender (buyer close, lifetime tick) that
            // won since the read above leaves this turn nothing to run on, and while the session
            // is running no ender can win (`end_parked_session` needs it parked).
            if !matches!(store.start_parked_turn(&job_id), Ok(true)) {
                let _ = store.set_turn_state(fid, TurnState::Refused, None, None, now_secs());
                self.turn_feedback(&job_id, &buyer, fid, ReasonCode::SessionExpired)
                    .await;
                return;
            }
            let _ = store.set_turn_state(fid, TurnState::Reviewing, None, None, now_secs());
            let end = self.run_hook_turn(&turn, &offer, &record).await;
            let _ = store.set_session_state(&job_id, SessionState::Parked, now_secs());
            if let HookTurnEnd::Refused(failure) = end {
                let TurnFailure {
                    code,
                    detail,
                    feedback,
                    said,
                } = failure;
                opline!(
                    "seller node session job_id={job_id}: turn {} not delivered ({}: {detail})",
                    turn.turn,
                    code.as_str()
                );
                let _ = store.set_turn_state(fid, TurnState::Refused, None, None, now_secs());
                let sizes = buyer_sizes(code, &detail);
                self.turn_feedback_with(&job_id, &buyer, fid, code, feedback, said.as_deref(), sizes)
                    .await;
            }
            if store.session_close_requested(&job_id).unwrap_or(false)
                && let Ok(Some(record)) = store.session(&job_id)
            {
                self.end_session_now(record, SessionState::Closed).await;
            }
            return;
        }
        // §5.5 holder gate: the container is never started without the firewall it was created
        // into, nor with an orchestrator older than the inputs protocol (failure tests 6, 14).
        let protocol = record.orchestrator_version.parse::<u32>().unwrap_or(0);
        let gate = match record.holder.clone() {
            Some(holder) => {
                // The holder's own state first, then (only for a running holder) its namespace's
                // address and default route, read by an unprivileged helper joined to it. Both
                // run before any job container starts; a probe that cannot answer expires the
                // session (`holder_network_lost`) rather than starting a turn into a dead network.
                let labels = crate::sandbox_netns::helper_label_args(
                    &job_id,
                    &self.seller_pubkey.to_hex(),
                    crate::sandbox_netns::cleanup_after_unix(turn.deadline_unix),
                );
                // runsc only: gVisor's netstack takes the holder's IPv4 address and routes when the
                // job container joins and does not hand them back, so a parked runsc holder is
                // restored from docker's record and its whole containment re-verified before the
                // turn starts (`session_gc::resume_holder_network`). runc seats: probe only.
                let runsc_policy = self.runsc_session_policy(&record);
                // Every docker call here — the holder-state inspect, the network probe, the runsc
                // restore and its re-verify — is bounded (per call and in total, ONE clock started
                // here, before the queue). A probe/restore timeout is a docker error like any other:
                // fail closed, `holder_network_lost`. A holder-state inspect that times out is
                // `HolderObservation::Unanswered`, which also expires as `holder_network_lost`.
                let mut bounded = session_gc::BoundedDockerCli::for_holder_network();
                let observed = tokio::task::spawn_blocking(move || {
                    let observed = session_gc::observe_holder(&mut bounded, &holder);
                    let network = if matches!(observed, session::HolderObservation::Running { .. })
                    {
                        session_gc::resume_holder_network(
                            &mut bounded,
                            &holder,
                            crate::sandbox_netns::DEFAULT_NETFILTER_IMAGE,
                            &labels,
                            runsc_policy
                                .as_ref()
                                .map(|p| p.as_ref().map_err(Clone::clone)),
                        )
                    } else {
                        (session::HolderNetwork::NotProbed, false)
                    };
                    (observed, network.0, network.1)
                })
                .await
                .unwrap_or((
                    session::HolderObservation::Missing,
                    session::HolderNetwork::NotProbed,
                    false,
                ));
                if observed.2 {
                    opline!(
                        "seller node session job_id={job_id}: runsc holder network restored from docker's record; containment re-verified"
                    );
                }
                let observed = (observed.0, observed.1);
                if let session::HolderObservation::Unanswered(error) = &observed.0 {
                    opline!(
                        "seller node session job_id={job_id}: holder state check failed ({error})"
                    );
                }
                if let (session::HolderObservation::Running { .. }, network) = &observed
                    && *network != session::HolderNetwork::Up
                {
                    opline!(
                        "seller node session job_id={job_id}: holder network check failed ({network:?})"
                    );
                }
                session::resume_gate(
                    record.holder_started_at.as_deref(),
                    &observed.0,
                    protocol,
                    &observed.1,
                )
            }
            // An uncontained docker seat has no holder to verify.
            None if protocol >= session::SESSION_PROTOCOL => session::ResumeGate::Start,
            None => session::ResumeGate::Expire("orchestrator_too_old"),
        };
        if let session::ResumeGate::Expire(why) = gate {
            opline!("seller node session job_id={job_id}: expired at resume ({why})");
            self.end_session_now(record, SessionState::Expired).await;
            let _ = store.set_turn_state(fid, TurnState::Refused, None, None, now_secs());
            self.turn_feedback(&job_id, &buyer, fid, ReasonCode::SessionExpired)
                .await;
            return;
        }
        let _ = store.set_session_state(&job_id, SessionState::Running, now_secs());
        let _ = store.set_turn_state(fid, TurnState::Reviewing, None, None, now_secs());
        let outcome = self.resume_turn(&turn, &offer, &record).await;
        let _ = store.set_session_state(&job_id, SessionState::Parked, now_secs());
        match outcome {
            Ok(ResumeEnd::Deferred) => {
                // Draining: nothing ran and nothing is published; the turn row stays as it is and
                // the restarted seller's `recover_sessions` re-drives it.
                opline!(
                    "seller node session job_id={job_id}: turn {} left for the restarted seller (draining)",
                    turn.turn
                );
            }
            Ok(ResumeEnd::Delivered) => {
                if let Some(gc) = self.session_gc() {
                    let (job, container) = (job_id.clone(), record.container.clone());
                    let _ = tokio::task::spawn_blocking(move || {
                        gc.measure_and_record(&mut RealDockerCli, &job, &container)
                    })
                    .await;
                }
            }
            Err(failure) => {
                let TurnFailure {
                    code,
                    detail,
                    feedback,
                    said,
                } = failure;
                opline!(
                    "seller node session job_id={job_id}: turn {} not delivered ({}: {detail})",
                    turn.turn,
                    code.as_str()
                );
                let _ = store.set_turn_state(fid, TurnState::Refused, None, None, now_secs());
                let sizes = buyer_sizes(code, &detail);
                self.turn_feedback_with(&job_id, &buyer, fid, code, feedback, said.as_deref(), sizes)
                    .await;
            }
        }
        if store.session_close_requested(&job_id).unwrap_or(false)
            && let Ok(Some(record)) = store.session(&job_id)
        {
            self.end_session_now(record, SessionState::Closed).await;
        }
    }

    /// `None` unless this seat's sandbox runtime is `runsc`. On a runsc seat: the containment turn 1
    /// installed into the session's holder, rebuilt from the recorded proxy address, the session's
    /// resolver file and what setup recorded it installed (egress interface, tc classifier, proxy
    /// pinhole) — or why it could not be. A session parked before that was recorded falls back to this
    /// seat's current `proxy_port_range`, as before.
    fn runsc_session_policy(
        &self,
        record: &SessionRecord,
    ) -> Option<Result<session_gc::ExpectedContainment, String>> {
        let home = self.node.home();
        let config = home.config.sandbox.as_ref()?;
        if config.runtime.as_deref().map(str::trim) != Some("runsc") {
            return None;
        }
        let paths = session_gc::SessionPaths::for_job(&home.root, &record.job_id);
        let resolv = std::fs::read_to_string(&paths.resolv_conf).ok();
        Some(session_gc::expected_containment(
            record,
            resolv.as_deref(),
            || {
                SandboxPolicy::from_config(Some(config))
                    .map(|sandbox| sandbox.proxy_ports())
                    .map_err(|e| format!("sandbox policy: {e}"))
            },
        ))
    }

    /// The private-lane review request of follow-up `fid` (§9): the signed carriers and encrypted
    /// bodies of this and the earlier follow-ups plus the earlier deliveries, trimmed to what seals.
    /// `Ok(None)`: not a private job, or no follow-up review configured. `Err`: too large to review
    /// even without history (#1349): the turn is refused `turn_too_large` and nothing runs.
    #[allow(clippy::type_complexity)]
    fn private_followup_request(
        &self,
        job_id: &str,
        fid: &str,
        n: u32,
        buyer: &str,
        private: bool,
    ) -> Result<Option<Result<crate::review::private::Request, String>>, (ReasonCode, String)> {
        let home = self.node.home();
        let store = self.node.store();
        let seller_pubkey = self.seller_pubkey.to_hex();
        Ok(
            if private
                && matches!(
                    self.node
                        .home()
                        .config
                        .review
                        .enabled(crate::kinds::SESSION_FOLLOWUP_KIND, buyer),
                    Ok(true)
                )
            {
                let turns: Vec<SessionTurnRecord> = store
                    .turns(job_id)
                    .map(|turns| {
                        turns
                            .into_iter()
                            .filter(|t| t.turn < n && t.state != TurnState::Refused)
                            .collect()
                    })
                    .unwrap_or_default();
                let earlier: Vec<String> = turns.iter().map(|t| t.followup_id.clone()).collect();
                // Earlier deliveries (§9): turn 1's published RESULT, then each earlier
                // turn's with the follow-up it answers. The reviewer re-authenticates each
                // and keeps one line (turn, status, commit); unpublished ones are skipped.
                let turn_one = store
                    .outbox_row(&format!("result:{job_id}"))
                    .ok()
                    .flatten()
                    .and_then(|(_, _, id)| id);
                let deliveries: Vec<(String, Option<String>)> = turn_one
                    .map(|id| (id, None))
                    .into_iter()
                    .chain(turns.iter().filter_map(|t| {
                        t.result_id
                            .clone()
                            .map(|id| (id, Some(t.followup_id.clone())))
                    }))
                    .collect();
                match crate::review::private::followup_request(
                    home,
                    &seller_pubkey,
                    job_id,
                    &earlier,
                    fid,
                    &deliveries,
                ) {
                    Err(crate::review::private::FollowUpRequestError::TooLarge {
                        needed,
                        limit,
                    }) => {
                        return Err(too_large(needed, limit));
                    }
                    Err(error) => Some(Err(error.to_string())),
                    Ok(request) => Some(Ok(request)),
                }
            } else {
                None
            },
        )
    }

    /// Start the follow-up review of `fid` (§6.1 step 2) on the local set and return where its
    /// verdict lands: `pass` once it passed (or no review applies), `fail(failure)` when it was
    /// refused or could not be had before `usable_deadline`, `defer` when a drain stopped it. A
    /// private follow-up is reviewed only over the encrypted lane; a request that could not be built
    /// withholds it. Availability errors are retried ([`followup_review_with_retry`]). The task stops
    /// as soon as nobody waits for its verdict (a container that exited first), so a dead turn is
    /// never reviewed in the background. Shared by the container turn (overlapped with the start)
    /// and the hook turn (awaited before anything runs).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_followup_review<T: 'static>(
        &self,
        job_id: &str,
        fid: &str,
        buyer: &str,
        usable_deadline: u64,
        review: crate::review::ReviewConfig,
        private: bool,
        private_request: Option<Result<crate::review::private::Request, String>>,
        pass: T,
        fail: impl FnOnce(TurnFailure) -> T + 'static,
        defer: T,
    ) -> tokio::sync::oneshot::Receiver<T> {
        let (mut tx, rx) = tokio::sync::oneshot::channel();
        let home = self.node.home();
        let buyer = buyer.to_owned();
        let (client, relay) = (self.client.clone(), self.relay_url.clone());
        let subject = crate::review::Subject {
            offer: job_id.to_owned(),
            event: fid.to_owned(),
            kind: crate::kinds::SESSION_FOLLOWUP_KIND,
            commit: None,
        };
        let review_home = home.clone();
        let review_signer = self.node.signer().clone();
        let drain = self.drain.clone();
        let (job, followup) = (job_id.to_owned(), fid.to_owned());
        #[cfg(test)]
        let scripted = self.followup_reviews_for_test.clone();
        tokio::task::spawn_local(async move {
            // Every finished attempt is written, so `maxplayer review status <fid>` shows a review
            // that is blocked and retrying, not only the final answer.
            let record = |result: &Result<Option<String>, String>| {
                if let Err(error) = crate::review::state::completed(&review_home.root, &subject, result)
                {
                    opline!(
                        "seller node session job_id={job}: follow-up {followup} review status write failed ({error})"
                    );
                }
            };
            let review_run = async {
                match review.enabled(subject.kind, &buyer) {
                    Ok(false) => {
                        record(&Ok(None));
                        FollowupReview::Passed
                    }
                    // Never the public lane for a private follow-up; a request that cannot be
                    // built withholds the follow-up (nothing runs, nothing is charged).
                    Ok(true) if private => match private_request {
                        Some(Ok(request)) => {
                            followup_review_with_retry(
                                &job,
                                &followup,
                                usable_deadline,
                                &drain,
                                now_unix,
                                record,
                                || async {
                                    #[cfg(test)]
                                    if let Some(answer) = scripted.lock().unwrap().pop_front() {
                                        return answer;
                                    }
                                    crate::review::private::check(
                                        &review_home,
                                        &client,
                                        crate::review::private::Identity::Seller(&review_signer),
                                        &request,
                                        &buyer,
                                    )
                                    .await
                                },
                            )
                            .await
                        }
                        Some(Err(error)) => withheld_without_review(
                            &job,
                            &followup,
                            record,
                            format!("private follow-up review request unavailable ({error}); withheld"),
                        ),
                        None => withheld_without_review(
                            &job,
                            &followup,
                            record,
                            "private follow-up review unavailable; withheld".into(),
                        ),
                    },
                    Ok(true) => {
                        let transport = crate::review::wire::RelayTransport {
                            client: &client,
                            relay: &relay,
                        };
                        followup_review_with_retry(
                            &job,
                            &followup,
                            usable_deadline,
                            &drain,
                            now_unix,
                            record,
                            || async {
                                #[cfg(test)]
                                if let Some(answer) = scripted.lock().unwrap().pop_front() {
                                    return answer;
                                }
                                crate::review::wire::check(
                                    &transport, &review, &relay, &subject, &buyer, false,
                                )
                                .await
                            },
                        )
                        .await
                    }
                    Err(error) => withheld_without_review(&job, &followup, record, error),
                }
            };
            let verdict = tokio::select! {
                biased;
                () = tx.closed() => {
                    opline!(
                        "seller node session job_id={job}: follow-up {followup} review stopped: the turn ended first"
                    );
                    return;
                }
                verdict = review_run => verdict,
            };
            let _ = tx.send(match verdict {
                FollowupReview::Passed => pass,
                FollowupReview::Failed(reason) => fail(followup_review_failure(&reason)),
                FollowupReview::Drained => {
                    opline!(
                        "seller node session job_id={job}: follow-up {followup} review stopped by a drain; the turn is left for the restarted seller"
                    );
                    defer
                }
            });
        });
        rx
    }

    /// The resumed container run and the turn's RESULT (§6.1 steps 2–4, §7, §8.2).
    async fn resume_turn(
        &self,
        turn: &SessionTurnRecord,
        offer: &Offer,
        record: &SessionRecord,
    ) -> Result<ResumeEnd, TurnFailure> {
        let (job_id, fid, n, deadline) = (
            turn.job_id.as_str(),
            turn.followup_id.as_str(),
            turn.turn,
            turn.deadline_unix,
        );
        let home = self.node.home();
        let store = self.node.store();
        let seller_pubkey = self.seller_pubkey.to_hex();
        let mut seller = home
            .config
            .seller
            .clone()
            .ok_or_else(|| setup("no [seller] config"))?;
        let private_execution =
            crate::seller_node::privacy::execution(home, &seller_pubkey, job_id).map_err(setup)?;
        if let Some(private) = &private_execution {
            seller.git_remote = private.remote.clone();
        }
        let private = private_execution.is_some();
        let contribution = private_execution
            .as_ref()
            .map(|p| p.contribution)
            .unwrap_or(matches!(store.contribution_pin(job_id), Ok(Some(_))));
        // Inline turns follow today's offer rule (see the spec note on §7.2).
        let inline_allowed = !contribution
            && offer
                .accepts_delivery
                .iter()
                .any(|mode| mode == gateway::DELIVERY_MODE_INLINE);
        let texts = store.turn_texts(job_id, n).map_err(setup)?;
        let text = texts
            .last()
            .cloned()
            .ok_or_else(|| setup("follow-up message missing"))?;
        // A private follow-up is reviewed ONLY over the encrypted lane (§9): its request
        // carries the signed carriers + encrypted bodies of this and earlier follow-ups, trimmed
        // to what seals. Built before anything starts, so a turn too large to review even
        // without history is refused with `turn_too_large` and nothing runs (#1349).
        let review = home.config.review.clone();
        let buyer = offer.buyer_pubkey.clone();
        let private_request = self.private_followup_request(job_id, fid, n, &buyer, private)?;
        let sandbox = SandboxPolicy::from_config(home.config.sandbox.as_ref()).map_err(setup)?;
        let delivery_policy = sandbox
            .container_delivery()
            .ok_or_else(|| setup("container delivery is not enabled for this seat"))?;
        let (agent_command, agent_label, harness) = {
            // Same resolver as turn 1 (review r1 #1): the claim pin decides, an unpinned session
            // stays on ACP entries, and a follow-up never reaches a hook in this stage.
            let pin = store.claim_pin(job_id).map_err(setup)?;
            let selected = self
                .agents
                .for_execution(
                    pin.as_ref().map(|p| (p.label.as_str(), p.kind.as_str(), p.fingerprint.as_str())),
                    offer.requested_agent.as_deref(),
                    false,
                )
                .ok_or((
                    ReasonCode::CapabilityMissing,
                    "requested agent unavailable".to_owned(),
                ))?;
            (
                selected.agent.argv.clone(),
                selected.agent.name.clone(),
                selected.index,
            )
        };
        let identity = DeliveryAgentIdentity::for_seller(&seller_pubkey);
        let workdir = job_workdir(home, job_id);
        let branch = session::delivery_branch(private, job_id, n, Some(fid));
        let push_ref = crate::git_transport::delivery_ref(&branch);
        // Every turn binds the OFFER's job hash (spec §7.1 as amended): the v2 result validators
        // require `job-hash == job_hash(offer)`, and the receipt preimage already names the offer.
        // Turns stay distinct through the per-turn creq hash and the delivered commit/answer digest.
        let sentinel_hash = match private_execution.as_ref() {
            Some(p) => p.job_hash.clone(),
            None => crate::private_content::public_v2::execution_hash(
                home,
                job_id,
                &offer.task,
                offer.amount_sats,
            )
            .map_err(setup)?,
        };
        let io_dir = container_exchange_dir(&home.root, job_id);
        orch::create_exchange_dir(&io_dir).map_err(setup)?;
        let tool_endpoints = self.attach_held_tools(job_id).await.map_err(setup)?;
        let attachments = crate::seller_exec::JobAttachments::merge(
            tool_endpoints
                .iter()
                .map(crate::held_tool::JobToolEndpoint::attachments),
        );
        let lifetime =
            unified_job_timeout(deadline, now_secs()) + Duration::from_secs(orch::PUSH_MARGIN_SECS);
        // §6.4: a fresh credential proxy and new placeholders; the holder is the session's.
        let prepared = crate::seller_exec::prepare_resume_launch(
            &agent_command,
            &sandbox,
            &identity,
            lifetime,
            record.proxy_host.as_deref(),
        )
        .await
        .map_err(setup)?;
        let push_token = if !crate::delivery_transport::is_relay_git_locator(&seller.git_remote) {
            orch::PushTokenSource::None
        } else {
            match delivery_policy.token {
                crate::home::ContainerDeliveryToken::FreshAfterAgent => {
                    orch::PushTokenSource::FreshAfterAgent {
                        wait_secs: orch::FRESH_TOKEN_WAIT_SECS,
                    }
                }
                crate::home::ContainerDeliveryToken::LongLived => {
                    let expiry = orch::long_lived_expiration(
                        deadline,
                        now_secs(),
                        delivery_policy.token_cap_secs,
                    )
                    .map_err(|error| (ReasonCode::DeliveryFailed, error.to_string()))?;
                    let header = self
                        .mint_push_header(&seller.git_remote, &push_ref, Some(expiry))
                        .await
                        // A push-header failure is never a reply: no inline shape to weigh.
                        .map_err(|failure| turn_failure(failure, TurnStatus::Done, false))?;
                    orch::PushTokenSource::LongLived { header }
                }
            }
        };
        let fresh_mode = matches!(push_token, orch::PushTokenSource::FreshAfterAgent { .. });
        let nonce = random_nonce_hex().map_err(setup)?;
        let mut mcp_servers = prepared.mcp_servers.clone();
        mcp_servers.extend(attachments.mcp_servers.iter().cloned());
        let inputs = orch::Phase1Inputs {
            job_hash: sentinel_hash,
            seller_pubkey_hex: seller_pubkey.clone(),
            base: None,
            delivery_branch: branch.clone(),
            message: delivery_message(&text),
            author_date_unix: now_unix(),
            agent_argv: prepared.effective_command.clone(),
            codex_session: prepared.codex_session.clone(),
            workdir: std::path::PathBuf::from(CONTAINER_WORKDIR),
            out_dir: std::path::PathBuf::from(orch::CONTAINER_EXCHANGE_DIR),
            // Withheld: the prompt arrives through `prompt.json` after the review (§6.1).
            prompt: String::new(),
            deadline_unix: deadline,
            max_agent_attempts: 1,
            agent_env_names: prepared.env.iter().map(|(key, _)| key.clone()).collect(),
            mcp_servers,
            relay_url: seller.git_remote.clone(),
            push_token,
            handoff_nonce: nonce.clone(),
            session: Some(followup_session_inputs(
                &home.config,
                record,
                n,
                deadline,
                prepared.turn_env(),
            )),
            accepts_inline: inline_allowed,
        };
        orch::write_phase1_inputs(&io_dir.join(orch::PHASE1_INPUTS_FILE), &inputs)
            .map_err(setup)?;

        // §6.1 step 2: the review runs while the container starts and loads the conversation.
        let (prompt, reset_prompt) = turn_prompts(
            &text,
            &session::reset_history(&offer.task, &texts),
            inline_allowed,
        );
        let prompt = orch::SessionPrompt {
            nonce: nonce.clone(),
            prompt,
            reset_prompt,
        };
        // The review must pass with time for the agent before its wrap-up: a prompt released
        // after `wrap_up_unix` is cancelled at once.
        let rx = self.spawn_followup_review(
            job_id,
            fid,
            &buyer,
            session::wrap_up_at(deadline, home.config.sessions.wrap_up_secs),
            review,
            private,
            private_request,
            Release::Prompt(prompt),
            Release::Abort,
            Release::Defer,
        );
        let mut gate = ReleaseGate::new(rx);
        let _ = store.set_turn_state(fid, TurnState::Running, None, None, now_secs());
        let argv = crate::seller_exec::docker_start_argv(&record.container);
        let started = Instant::now();
        let mut child = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .map_err(|error| setup(format!("docker start: {error}")))?;
        opline!(
            "seller node session job_id={job_id}: turn {n} resumed container={}",
            record.container
        );
        let (exit, mut marker) = self
            .supervise_container(
                job_id,
                &mut child,
                &io_dir,
                &nonce,
                fresh_mode,
                &seller.git_remote,
                &push_ref,
                deadline,
                started,
                Some(&mut gate),
            )
            .await;
        if exit.is_err() {
            let _ = child.kill();
            let _ = child.wait();
            let name = record.container.clone();
            let _ = tokio::task::spawn_blocking(move || {
                RealDockerCli.run(&session_gc::stop_argv(&name))
            })
            .await;
        }
        if marker.is_none()
            && let Ok(Some(seen)) = orch::read_agent_done_marker(&io_dir, &nonce)
        {
            marker = Some(seen);
        }
        let turn_session = orch::read_outcome(&io_dir)
            .ok()
            .flatten()
            .filter(|outcome| outcome.handoff_nonce.as_deref() == Some(nonce.as_str()))
            .and_then(|outcome| outcome.agent)
            .and_then(|agent| agent.session);
        let result = match exit {
            Ok(status) => self.classify_container_outcome(
                job_id,
                &io_dir,
                status,
                marker.as_ref(),
                &branch,
                started,
                inline_allowed,
                &nonce,
                if inline_allowed {
                    InlineAnswerRule::SessionTurn
                } else {
                    InlineAnswerRule::Off
                },
            ),
            Err(failure) => Err(failure),
        };
        // Evidence, then park again: the container stays for the next turn (§5.2).
        cleanup_job_container(
            JobContainer::adopt(record.container.clone()),
            &workdir,
            workdir.join(seller_git::SELLER_RUN_LOG),
            prepared.forwarded_secrets.clone(),
            CleanupPolicy::CaptureThenPark,
        )
        .await;
        for endpoint in tool_endpoints {
            if let Err(error) = endpoint.detach().await {
                opline!("seller node session job_id={job_id}: {error}");
            }
        }
        let _ = std::fs::remove_dir_all(&io_dir);
        // The proxy stops here: this turn's placeholders are revoked (§6.4).
        drop(prepared);

        match &gate.verdict {
            Some(Release::Abort(failure)) => return Err(failure.clone()),
            Some(Release::Defer) => return Ok(ResumeEnd::Deferred),
            _ => {}
        }
        let status = turn_session
            .as_ref()
            .and_then(|s| TurnStatus::parse(&s.turn_status))
            .unwrap_or(TurnStatus::Done);
        let context_reset = turn_session.as_ref().is_some_and(|s| s.context_reset);
        let acp_session_id = turn_session.as_ref().and_then(|s| s.acp_session_id.clone());
        let delivery = match result {
            Ok(delivered) => TurnDelivery::Git(delivered),
            Err(ContainerDeliveryFailure::NoSentinel {
                last_agent_message: Some(message),
                usage,
                wall_time_ms,
                outcome_authentic: true,
                message_truncated: false,
                from_scratch: true,
                ..
            }) if inline_allowed
                && session::session_delivery_content(false, status, &message).is_some() =>
            {
                let answer = crate::engine::marked_inline_answer(&message)
                    .map(str::to_owned)
                    .unwrap_or(message);
                TurnDelivery::Inline {
                    answer,
                    usage,
                    wall_time_ms,
                }
            }
            Err(failure) => {
                if let ContainerDeliveryFailure::Agent(error) = &failure {
                    self.drop_harness(harness, harness_fault_for(error));
                }
                return Err(turn_failure(failure, status, inline_allowed));
            }
        };
        self.publish_turn_result(TurnResult {
            job_id,
            fid,
            turn: n,
            offer,
            git_remote: &seller.git_remote,
            branch: &branch,
            agent_command: &agent_command,
            agent_label: agent_label.as_deref(),
            status,
            context_reset,
            delivery,
            exec_metadata: None,
        })
        .await?;
        if let Err(error) =
            store.advance_session(job_id, n, None, acp_session_id.as_deref(), now_secs())
        {
            opline!("seller node session job_id={job_id}: session advance failed ({error})");
        }
        Ok(ResumeEnd::Delivered)
    }

    /// Co-sign, project and enqueue turn n's RESULT (§2.3, §7, §8.2): the per-turn tags, and on a
    /// priced job a fresh `creq` whose payment id is the follow-up id.
    async fn publish_turn_result(&self, r: TurnResult<'_>) -> Result<(), TurnFailure> {
        let home = self.node.home();
        let store = self.node.store();
        let seller_pubkey = self.seller_pubkey.to_hex();
        let offer = r.offer;
        let delivery_failed = |detail: String| TurnFailure::from((ReasonCode::DeliveryFailed, detail));
        let turn_creq = if offer.payment_mode.is_free() {
            None
        } else {
            Some(
                gateway::creq::build_seller_creq(
                    r.fid,
                    offer.amount_sats,
                    &offer.unit,
                    &home.config.accepted_mints,
                    &seller_pubkey,
                )
                .map_err(|error| delivery_failed(error.to_string()))?,
            )
        };
        let (integrity, kind, answer, commit, usage, wall_time_ms, message) = match &r.delivery {
            TurnDelivery::Git(delivered) => {
                let kind = seller_delivery_kind(r.git_remote, r.branch, &delivered.commit)
                    .map_err(|error| delivery_failed(error.to_string()))?;
                (
                    delivered.commit.clone(),
                    kind.as_str().to_owned(),
                    None,
                    Some(delivered.commit.clone()),
                    delivered.usage.clone(),
                    delivered.wall_time_ms,
                    delivered.last_agent_message.clone(),
                )
            }
            TurnDelivery::Inline {
                answer,
                usage,
                wall_time_ms,
            } => {
                if answer.len() > INLINE_ANSWER_MAX_BYTES {
                    opline!(
                        "seller node session job_id={}: turn {} reply is {} bytes, over the \
                         {INLINE_ANSWER_MAX_BYTES}-byte inline limit",
                        r.job_id,
                        r.turn,
                        answer.len()
                    );
                    return Err(reply_too_long());
                }
                // The buyer reviews a private turn's RESULT with the offer's whole task beside it,
                // and turn n ≥ 2 carries more tags than turn 1's reservation covered (`reply`,
                // `turn_status`, `context`, `creq`): measure exactly this result, with the tags
                // appended below, before anything is signed or published (#1441 review r1).
                let tags = crate::review::private::ResultTags {
                    followup_id: Some(r.fid),
                    status: r.status,
                    context_reset: r.context_reset,
                    turn_creq: turn_creq.as_deref(),
                };
                match crate::review::private::seller_inline_answer_fits(
                    home,
                    self.node.signer(),
                    r.job_id,
                    answer,
                    tags,
                )
                .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        opline!(
                            "seller node session job_id={}: turn {} reply ({} bytes) and this offer's \
                             task are too large for one delivery review; nothing delivered",
                            r.job_id,
                            r.turn,
                            answer.len()
                        );
                        return Err(TurnFailure {
                            code: ReasonCode::DeliveryFailed,
                            detail: "reply and task too large for one delivery review".into(),
                            feedback: TURN_REPLY_TOO_LARGE_TO_REVIEW_FEEDBACK,
                            said: None,
                        });
                    }
                    Err(error) => {
                        return Err(delivery_failed(format!(
                            "delivery review size check: {error}"
                        )));
                    }
                }
                (
                    crate::receipt::result_content_hash_hex(answer),
                    crate::receipt::DeliveryKind::Inline.as_str().to_owned(),
                    Some(answer.clone()),
                    None,
                    usage.clone(),
                    *wall_time_ms,
                    None,
                )
            }
        };
        let mut preimage = delivery_receipt_preimage(
            r.job_id,
            &offer.task,
            offer.amount_sats,
            &offer.buyer_pubkey,
            &seller_pubkey,
            &integrity,
            &kind,
            turn_creq.as_deref(),
        );
        crate::seller_node::privacy::bind_receipt_keyed(
            home,
            &seller_pubkey,
            r.job_id,
            &mut preimage,
            answer.as_deref(),
            Some(r.fid),
        )
        .map_err(|error| delivery_failed(error.to_string()))?;
        let seller_sig = match self
            .node
            .signer()
            .sign_receipt_hash(preimage.digest_hex())
            .await
        {
            Ok(Ok(sig)) => sig,
            Ok(Err(error)) => {
                return Err(delivery_failed(format!("receipt sign refused ({error})")));
            }
            Err(error) => return Err(delivery_failed(format!("signer actor gone ({error})"))),
        };
        let exec_metadata = match &r.exec_metadata {
            Some(metadata) => metadata.clone(),
            None => {
                seller_exec_metadata(r.agent_command, r.agent_label, wall_time_ms, usage.as_ref())
            }
        };
        let mut draft = match (&commit, &answer) {
            (Some(commit), _) => {
                // A git turn's question is the result content (§7.2).
                let content = match (r.status, message.as_deref()) {
                    (TurnStatus::NeedsInput, Some(question)) => {
                        format!("{question}\n\ndelivery commit {commit}")
                    }
                    _ => format!("delivery commit {commit}"),
                };
                let mut draft = git_result_draft(
                    r.job_id,
                    &offer.buyer_pubkey,
                    result_output(offer),
                    r.git_remote,
                    r.branch,
                    commit,
                    offer.amount_sats,
                    &preimage.job_hash,
                    &seller_sig,
                    content,
                    &exec_metadata,
                );
                if let Some(extra) = contribution_result_envelope_tags(
                    store,
                    self.node.signer(),
                    r.job_id,
                    &seller_pubkey,
                    r.git_remote,
                    r.branch,
                    commit,
                )
                .await
                .map_err(delivery_failed)?
                {
                    draft.tags.extend(extra);
                }
                draft
            }
            (None, Some(answer)) => gateway::inline_result_draft(
                r.job_id,
                &offer.buyer_pubkey,
                result_output(offer),
                offer.amount_sats,
                &preimage.job_hash,
                &seller_sig,
                answer,
                &exec_metadata,
            ),
            (None, None) => return Err(delivery_failed("nothing to deliver".into())),
        };
        session::append_result_tags(
            &mut draft,
            Some(r.fid),
            r.status,
            r.context_reset,
            turn_creq.as_deref(),
        );
        let draft = crate::seller_node::privacy::project_keyed(
            home,
            &seller_pubkey,
            r.job_id,
            draft,
            None,
            Some(r.fid),
        )
        .map_err(|error| delivery_failed(error.to_string()))?;
        let now = now_unix();
        store
            .deliver_turn_and_enqueue(
                r.fid,
                r.job_id,
                r.turn,
                commit.as_deref(),
                &draft,
                now,
                now + RESULT_PUBLISH_WINDOW_SECS,
                now,
            )
            .map_err(|error| delivery_failed(error.to_string()))?;
        let key = format!("result:{}", r.fid);
        self.publish_now(&key).await;
        // #1299 advisor r1: a PRIVATE turn's encrypted copies go out on the content flush, not with
        // the carrier above. Flush now, as `execute_job` does, rather than on a later paced pass.
        self.drain(DrainMode::Routine, true).await;
        if let Ok(Some((_, _, Some(result_id)))) = store.outbox_row(&key) {
            let _ = store.set_turn_result(r.fid, &result_id);
        }
        opline!(
            "seller node session delivered job_id={} turn={} status={} {}",
            r.job_id,
            r.turn,
            r.status.as_str(),
            commit
                .map(|c| format!("commit={c}"))
                .unwrap_or_else(|| "inline".into())
        );
        Ok(())
    }

    /// Turn 1 ended normally on a session claim (§5.2 step 4): write the session record with the
    /// holder's `StartedAt`, the container's image and the orchestrator's protocol, then measure.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn park_first_turn(
        &self,
        job_id: &str,
        buyer: &str,
        container: &str,
        holder: Option<String>,
        proxy_host: Option<String>,
        installed: Option<crate::sandbox_netns::InstalledEgress>,
        harness: &str,
        outcome: &orch::SessionOutcome,
        base_oid: Option<&str>,
    ) {
        let (probe_holder, probe_container) = (holder.clone(), container.to_owned());
        let observed = tokio::task::spawn_blocking(move || {
            let started = probe_holder.map(|h| session_gc::observe_holder(&mut RealDockerCli, &h));
            let image = RealDockerCli
                .run(&crate::seller_exec::container_image_argv(&probe_container))
                .map(|out| out.trim().to_owned())
                .unwrap_or_default();
            (started, image)
        })
        .await;
        let (holder_started_at, image_id) = match observed {
            Ok((Some(session::HolderObservation::Running { started_at }), image)) => {
                (Some(started_at), image)
            }
            Ok((_, image)) => (None, image),
            Err(_) => (None, String::new()),
        };
        let (holder_egress_dev, holder_classifier, holder_proxy_ports) =
            session_gc::installed_egress_columns(installed.as_ref());
        let record = SessionRecord {
            job_id: job_id.to_owned(),
            buyer_pubkey: buyer.to_owned(),
            container: container.to_owned(),
            holder,
            holder_started_at,
            image_id,
            orchestrator_version: outcome.session_protocol.to_string(),
            acp_session_id: outcome.acp_session_id.clone(),
            harness: harness.to_owned(),
            model: None,
            turn: 1,
            last_turn_at: now_secs(),
            disk_bytes: 0,
            state: SessionState::Parked,
            proxy_host,
            base_oid: base_oid.map(str::to_owned),
            holder_egress_dev,
            holder_classifier,
            holder_proxy_ports,
            kind: crate::session::SessionKind::Container,
        };
        if let Err(error) = self.node.store().put_session(&record) {
            opline!(
                "seller node session job_id={job_id}: record write failed ({error}); the parked container is left to the sweep"
            );
            return;
        }
        opline!("seller node session job_id={job_id}: parked after turn 1 container={container}");
        if let Some(gc) = self.session_gc() {
            let (job, container) = (job_id.to_owned(), container.to_owned());
            let _ = tokio::task::spawn_blocking(move || {
                gc.measure_and_record(&mut RealDockerCli, &job, &container)
            })
            .await;
        }
    }

    /// Turn n ≥ 2 of a HOOK session (hook-agents §8.2): the follow-up review awaited before anything
    /// runs, dispatch by the claim pin, inputs re-materialized, the staged-outcome check keyed by the
    /// follow-up id, one hook call with `turn = n` and the follow-up text, then the turn's RESULT
    /// through [`Self::publish_turn_result`] as an inline delivery. No docker call is made.
    async fn run_hook_turn(
        &self,
        turn: &SessionTurnRecord,
        offer: &Offer,
        record: &SessionRecord,
    ) -> HookTurnEnd {
        let (job_id, fid, n, deadline) = (
            turn.job_id.as_str(),
            turn.followup_id.as_str(),
            turn.turn,
            turn.deadline_unix,
        );
        let home = self.node.home();
        let store = self.node.store();
        let seller_pubkey = self.seller_pubkey.to_hex();
        let refuse = |failure: (ReasonCode, String)| HookTurnEnd::Refused(failure.into());
        let private = match crate::seller_node::privacy::execution(home, &seller_pubkey, job_id) {
            Ok(execution) => execution.is_some(),
            Err(error) => return refuse(setup(error)),
        };
        // Exactly this follow-up's message: the one its review and result name. A turn journaled
        // without its text (a crash between the two writes) is refused, never run on another
        // follow-up's message.
        let text = match store.turn_text(fid) {
            Ok(Some(text)) => text,
            Ok(None) => return refuse(setup("follow-up message missing")),
            Err(error) => return refuse(setup(error)),
        };
        let buyer = offer.buyer_pubkey.clone();
        // 1. The review, exactly as the container turn builds it, awaited: the buyer's text reaches
        // the hook only after it passed. A refusal withholds the turn, unpaid.
        let private_request = match self.private_followup_request(job_id, fid, n, &buyer, private) {
            Ok(request) => request,
            Err(failure) => return refuse(failure),
        };
        // The review must pass with time for the hook before its publish cutoff.
        let verdict = self
            .spawn_followup_review(
                job_id,
                fid,
                &buyer,
                turn.deadline_unix.saturating_sub(crate::hook::PUBLISH_MARGIN_SECS),
                home.config.review.clone(),
                private,
                private_request,
                Ok(Ok(())),
                |failure| Ok(Err(failure)),
                Err(()),
            )
            .await
            .unwrap_or_else(|_| {
                Ok(Err((
                    ReasonCode::ExecutionFailed,
                    "review task ended without a verdict".to_owned(),
                )
                    .into()))
            });
        match verdict {
            Ok(Ok(())) => {}
            Ok(Err(failure)) => return HookTurnEnd::Refused(failure),
            // Draining: the turn row stays `reviewing` for the restarted seller.
            Err(()) => return HookTurnEnd::Deferred,
        }
        let _ = store.set_turn_state(fid, TurnState::Running, None, None, now_secs());
        // 2. The staged outcome first (§7.1): an answer the hook already gave for this follow-up is
        // re-delivered, never re-run. An unreadable row defers.
        let staged = match store.hook_outcome(fid) {
            Ok(staged) => staged,
            Err(error) => {
                opline!(
                    "seller node session job_id={job_id}: turn {n} staged hook outcome unreadable ({error}); deferred"
                );
                return HookTurnEnd::Deferred;
            }
        };
        // 3. Dispatch by the pin. A staged answer does not need the live entry, only its label.
        let pin = match store.claim_pin(job_id) {
            Ok(pin) => pin,
            Err(error) => return refuse(setup(error)),
        };
        let label = pin
            .as_ref()
            .map_or_else(|| record.harness.clone(), |pin| pin.label.clone());
        let selected = pin.as_ref().and_then(|pin| {
            self.agents
                .for_execution(
                    Some((&pin.label, &pin.kind, &pin.fingerprint)),
                    offer.requested_agent.as_deref(),
                    true,
                )
                .filter(|selected| selected.agent.kind.is_hook())
                .map(|selected| {
                    (
                        selected.index,
                        selected.agent.argv.clone(),
                        selected.agent.kind.clone(),
                    )
                })
        });
        let model = match selected.as_ref().map(|(_, _, kind)| kind) {
            Some(crate::seller_agents::AgentKind::Hook { model, .. }) => model.clone(),
            _ => None,
        };
        let (status, answer, wall_ms) = match staged {
            Some(row) => {
                opline!(
                    "seller node session job_id={job_id}: turn {n} re-delivering the staged hook outcome (hook not re-run)"
                );
                (row.status, row.answer, row.wall_time_ms)
            }
            None => {
                let Some((harness, argv, _)) = selected else {
                    return HookTurnEnd::refused(
                        ReasonCode::CapabilityMissing,
                        "the hook this session was claimed with is no longer configured as it was"
                            .into(),
                    );
                };
                match self
                    .call_hook_turn(
                        job_id, fid, n, deadline, &text, offer, harness, &argv, &label,
                    )
                    .await
                {
                    Ok(outcome) => outcome,
                    Err(end) => return end,
                }
            }
        };
        let Some(status) = TurnStatus::parse(&status) else {
            return HookTurnEnd::refused(
                ReasonCode::ExecutionFailed,
                format!("staged status {status} unknown"),
            );
        };
        // 4. The turn's RESULT, inline, bound to the follow-up id as every turn's answer is.
        let metadata = super::hook_run::hook_exec_metadata(&label, model.as_deref(), wall_ms);
        let published = self
            .publish_turn_result(TurnResult {
                job_id,
                fid,
                turn: n,
                offer,
                git_remote: "",
                branch: "",
                agent_command: &[],
                agent_label: Some(&label),
                status,
                context_reset: false,
                delivery: TurnDelivery::Inline {
                    answer,
                    usage: None,
                    wall_time_ms: wall_ms,
                },
                exec_metadata: Some(metadata),
            })
            .await;
        if let Err(failure) = published {
            return HookTurnEnd::Refused(failure.on_hook_seat());
        }
        if let Err(error) = store.advance_session(job_id, n, None, None, now_secs()) {
            opline!("seller node session job_id={job_id}: session advance failed ({error})");
        }
        HookTurnEnd::Delivered
    }

    /// Run the hook once for turn `n` (§8.2 step 3) and stage what it gave. `Ok`: the staged
    /// (status, answer, wall ms); `Err`: how the turn ends without a delivery.
    #[allow(clippy::too_many_arguments)]
    async fn call_hook_turn(
        &self,
        job_id: &str,
        fid: &str,
        n: u32,
        deadline: u64,
        text: &str,
        offer: &Offer,
        harness: usize,
        argv: &[String],
        label: &str,
    ) -> Result<(String, String, u64), HookTurnEnd> {
        use crate::hook::{self, JobOutcome};
        let store = self.node.store();
        // Every hook group of this SESSION, not only this follow-up's: a retried turn (a fresh
        // follow-up id) must not run beside an earlier call still alive in the same directory.
        if !super::hook_run::reap_journaled_groups_of_job(store, job_id) {
            opline!(
                "seller node session job_id={job_id}: turn {n}: an earlier hook call is not resolved; deferred"
            );
            return Err(HookTurnEnd::Deferred);
        }
        // §5.1 `history`: the earlier delivered (or declined) turns, so an agent with no memory of
        // its own (a webhook or scheduled routine) can answer a follow-up that refers back. Read
        // before the attempt is journaled, so an unreadable history leaves no attempt row behind.
        let history = hook_turn_history(store, job_id, n, fid, &offer.task).map_err(|error| {
            HookTurnEnd::refused(
                ReasonCode::ExecutionFailed,
                format!("session history unreadable ({error})"),
            )
        })?;
        let attempt = match store.begin_hook_attempt(fid, job_id, now_unix()) {
            Ok(Some(attempt)) => attempt,
            Ok(None) => {
                opline!(
                    "seller node session job_id={job_id}: turn {n}: an earlier hook call is still journaled; deferred"
                );
                return Err(HookTurnEnd::Deferred);
            }
            Err(error) => {
                return Err(HookTurnEnd::refused(
                    ReasonCode::ExecutionFailed,
                    format!("attempt journal: {error}"),
                ));
            }
        };
        let workdir = job_workdir(self.node.home(), job_id);
        // §6: the inputs are re-materialized from the pinned baseline for every turn, so whatever
        // an earlier turn changed under `inputs/` is restored.
        let inputs = self.prepare_hook_dir(job_id, &workdir).map_err(|error| {
            HookTurnEnd::refused(
                ReasonCode::ExecutionFailed,
                format!("inputs unavailable ({error})"),
            )
        })?;
        let event = hook::job_event(
            fid,
            attempt,
            super::hook_run::HOOK_ANSWER_MAX_BYTES,
            job_id,
            n,
            true,
            text,
            offer.output.as_deref(),
            inputs.as_deref(),
            deadline.saturating_sub(hook::PUBLISH_MARGIN_SECS),
            Some(&history),
        );
        let cutoff = hook::job_cutoff(deadline, now_secs(), Instant::now());
        opline!(
            "seller node session job_id={job_id}: turn {n} running {label} (attempt {attempt})"
        );
        let report = self
            .run_hook_call(job_id, argv, event, &workdir, cutoff, fid, attempt)
            .await
            .map_err(|error| {
                HookTurnEnd::refused(
                    ReasonCode::ExecutionFailed,
                    format!("runner task failed ({error})"),
                )
            })?;
        let wall_ms = u64::try_from(report.wall.as_millis()).unwrap_or(u64::MAX);
        match hook::classify_job(&report, super::hook_run::HOOK_ANSWER_MAX_BYTES) {
            JobOutcome::Answer(answer) => {
                let row = crate::seller_node::store::HookOutcomeRow {
                    invocation: fid.to_owned(),
                    job_id: job_id.to_owned(),
                    turn: n,
                    status: answer.status.as_str().to_owned(),
                    answer: answer.answer,
                    wall_time_ms: wall_ms,
                };
                let row = store
                    .stage_hook_outcome(&row, now_unix())
                    .map_err(|error| {
                        HookTurnEnd::refused(
                            ReasonCode::ExecutionFailed,
                            format!("outcome stage failed ({error})"),
                        )
                    })?;
                Ok((row.status, row.answer, row.wall_time_ms))
            }
            JobOutcome::TooLarge { bytes, cap } => {
                opline!(
                    "seller node session job_id={job_id}: turn {n} answer is {bytes} bytes, over the {cap}-byte limit"
                );
                // The buyer reads the size too (the limit is in the text).
                Err(HookTurnEnd::Refused(TurnFailure {
                    said: Some(format!("the answer was {bytes} bytes")),
                    ..reply_too_long().on_hook_seat()
                }))
            }
            JobOutcome::CannotDeliver(reason) => {
                // A declined follow-up gives its turn number back: the buyer's next follow-up may
                // come under the same number, and evicts this one's `session_turns` row. Keep what
                // was asked and why it was declined, so the next turn's `history` shows it.
                if let Err(error) =
                    store.record_hook_decline(fid, job_id, n, text, &reason, now_unix())
                {
                    opline!(
                        "seller node session job_id={job_id}: turn {n}: decline not kept for history ({error})"
                    );
                }
                Err(HookTurnEnd::Refused(hook_declined(&reason)))
            }
            JobOutcome::Interrupted => {
                opline!(
                    "seller node session job_id={job_id}: turn {n} interrupted by daemon shutdown; re-driven at the next start"
                );
                Err(HookTurnEnd::Deferred)
            }
            JobOutcome::OutOfTime { started } => {
                self.drop_harness(harness, Some(ExecutionFailure::DeadlineExceeded));
                Err(HookTurnEnd::refused(
                    ReasonCode::ExecutionFailed,
                    format!(
                        "{} the deadline cutoff",
                        if started {
                            "killed at"
                        } else {
                            "not started: past"
                        }
                    ),
                ))
            }
            JobOutcome::Broken(why) => {
                self.drop_harness(harness, Some(ExecutionFailure::Harness(Fault::Unproven)));
                Err(HookTurnEnd::refused(
                    ReasonCode::ExecutionFailed,
                    format!("hook broke the contract ({why})"),
                ))
            }
        }
    }

    /// Send `close` to the hook a session was claimed with (hook-agents §5.3), detached: it never
    /// holds a slot or the caller, at most [`HOOK_CLOSES_AT_ONCE`] run at a time, and its exit status
    /// is ignored. cwd is the seller home (the job directory is already gone). A session whose hook
    /// is no longer configured as claimed gets none.
    pub(super) fn send_hook_close(&self, job_id: &str) {
        let pin = self.node.store().claim_pin(job_id).ok().flatten();
        let argv = pin.as_ref().and_then(|pin| {
            self.agents
                .for_execution(Some((&pin.label, &pin.kind, &pin.fingerprint)), None, true)
                .filter(|selected| selected.agent.kind.is_hook())
                .map(|selected| selected.agent.argv.clone())
        });
        let Some(argv) = argv else {
            opline!(
                "seller node session job_id={job_id}: no close sent (the session's hook is no longer configured as claimed)"
            );
            return;
        };
        let (cwd, job) = (self.node.home().root.clone(), job_id.to_owned());
        tokio::spawn(async move {
            let Ok(_permit) = HOOK_CLOSES.acquire().await else {
                return;
            };
            let _ =
                tokio::task::spawn_blocking(move || crate::hook::close(&argv, &cwd, &job)).await;
        });
    }

    /// Hook sessions past their lifetime end here (hook-agents §8.3), on the runner's own tick
    /// whenever `[sessions] enabled`: the container GC runs only on a seat with a sandbox network,
    /// and a hook-only seat has none. Only parked sessions are judged; a running turn parks first.
    pub(super) async fn expire_hook_sessions(&self) {
        let lifetime = self.node.home().config.sessions.lifetime_secs;
        let now = now_secs();
        let parked: Vec<SessionRecord> = self
            .node
            .store()
            .sessions()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.kind == session::SessionKind::Hook && s.state == SessionState::Parked)
            .collect();
        let sizes: Vec<_> = parked.iter().map(SessionRecord::size).collect();
        for job in session::expired_by_lifetime(&sizes, now, lifetime) {
            if let Some(record) = parked.iter().find(|s| s.job_id == job) {
                opline!("seller node: session job_id={job} expired (parked past its lifetime)");
                self.end_session_now(record.clone(), SessionState::Expired)
                    .await;
            }
        }
    }

    /// Seller restart (§5.5): a session left `running` is stopped and parked; each unfinished
    /// follow-up is re-driven while its deadline is live, else answered `execution_failed`.
    pub(super) async fn recover_sessions(self: &Arc<Self>) {
        if !self.sessions_enabled() {
            return;
        }
        let store = self.node.store();
        for record in store.sessions().unwrap_or_default() {
            if record.state == SessionState::Running {
                // A hook session has no container to stop (hook-agents §8.3).
                if record.kind == session::SessionKind::Container {
                    let name = record.container.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        RealDockerCli.run(&session_gc::stop_argv(&name))
                    })
                    .await;
                }
                let _ = store.set_session_state(&record.job_id, SessionState::Parked, now_secs());
                opline!(
                    "seller node session resume: job_id={} stopped and parked",
                    record.job_id
                );
                // A buyer close that arrived while the interrupted turn ran was journaled, not
                // honored (the session was running): honor it now, before any re-drive.
                if record.kind == session::SessionKind::Hook
                    && store.session_close_requested(&record.job_id).unwrap_or(false)
                    && let Ok(Some(parked)) = store.session(&record.job_id)
                {
                    self.end_session_now(parked, SessionState::Closed).await;
                }
            }
        }
        let now = now_secs();
        for turn in store.unfinished_turns().unwrap_or_default() {
            if now >= turn.deadline_unix
                && matches!(turn.state, TurnState::Reviewing | TurnState::Running)
            {
                let _ =
                    store.set_turn_state(&turn.followup_id, TurnState::Refused, None, None, now);
                if let Ok(Some(offer)) = store.offer_row(&turn.job_id) {
                    self.turn_feedback(
                        &turn.job_id,
                        &offer.buyer_pubkey,
                        &turn.followup_id,
                        ReasonCode::ExecutionFailed,
                    )
                    .await;
                }
                continue;
            }
            if matches!(turn.state, TurnState::Reviewing | TurnState::Running) {
                let _ =
                    store.set_turn_state(&turn.followup_id, TurnState::Received, None, None, now);
            }
            opline!(
                "seller node session resume: re-driving job_id={} turn={}",
                turn.job_id,
                turn.turn
            );
            self.spawn_turn(turn.followup_id);
        }
    }
}

/// How a resumed container turn ended without a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeEnd {
    Delivered,
    /// A drain stopped its review: nothing ran, the turn row is left for `recover_sessions`.
    Deferred,
}

/// How a hook follow-up turn ended (hook-agents §8.2).
enum HookTurnEnd {
    Delivered,
    /// Refused with this reason; the session stays parked and the buyer may send the turn again.
    Refused(TurnFailure),
    /// Nothing decided (an earlier call not resolved, an unreadable staged row, a shutdown): the
    /// turn row is left as it is, and the next start's `recover_sessions` re-drives it.
    Deferred,
}

impl HookTurnEnd {
    /// An ordinary refusal: the code's own buyer text.
    fn refused(code: ReasonCode, detail: String) -> Self {
        Self::Refused((code, detail).into())
    }
}

/// At most this many hook `close` calls run at once (hook-agents §8.3).
const HOOK_CLOSES_AT_ONCE: usize = 4;
static HOOK_CLOSES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(HOOK_CLOSES_AT_ONCE);

enum TurnDelivery {
    Git(ContainerDelivery),
    Inline {
        answer: String,
        usage: Option<crate::driver::UsageMetadata>,
        wall_time_ms: u64,
    },
}

/// The `history` of hook turn `n` (follow-up `fid`, §5.1): every delivered turn before it and every
/// other declined follow-up, oldest first, turn 1's prompt being the offer's task, trimmed to
/// [`crate::hook::HISTORY_MAX_BYTES`].
pub(super) fn hook_turn_history(
    store: &crate::seller_node::store::SellerStore,
    job_id: &str,
    n: u32,
    fid: &str,
    task: &str,
) -> Result<crate::hook::History, crate::seller_node::store::StoreError> {
    let turns = store
        .hook_history(job_id, n, fid)?
        .into_iter()
        .filter_map(|row| {
            let prompt = if row.turn == 1 { Some(task.to_owned()) } else { row.text }?;
            Some(crate::hook::HistoryTurn {
                turn: row.turn,
                prompt,
                status: row.status,
                answer: row.answer,
            })
        })
        .collect();
    Ok(crate::hook::History::trimmed(turns))
}

/// The two prompts of a session turn n ≥ 2 (§7.2): the follow-up sent into a resumed conversation,
/// and the context-reset prompt sent when the conversation could not be reloaded.
///
/// BOTH restate the delivery rules. The turn-1 prompt states the ANSWER JOBS rule only once, and a
/// follow-up must not rely on the agent still remembering it: a context reset (and, field case
/// 2026-11-04, a runsc seat whose resume read back `messages=0`) starts a NEW conversation that
/// never saw turn 1, so the agent answered without `MAXPLAYER-ANSWER-V1`, left no files, and the
/// strict marker gate refused the turn `no_sentinel`. The rule is stated under the SAME condition
/// the turn's delivery gate uses (`inline_allowed`), from the same source as turn 1
/// ([`crate::seller_exec::inline_answer_rule`]), so prompt and gate cannot disagree and the wording
/// cannot drift. The gate itself is untouched.
fn turn_prompts(text: &str, reset_history: &str, inline_allowed: bool) -> (String, String) {
    let session_section = session::prompt_session_section();
    let rules = if inline_allowed {
        format!(
            "{}\n\n{session_section}",
            crate::seller_exec::inline_answer_rule()
        )
    } else {
        session_section
    };
    (
        format!("{text}\n\n{rules}"),
        format!("{reset_history}\n{rules}"),
    )
}

struct TurnResult<'a> {
    job_id: &'a str,
    fid: &'a str,
    turn: u32,
    offer: &'a Offer,
    git_remote: &'a str,
    branch: &'a str,
    agent_command: &'a [String],
    agent_label: Option<&'a str>,
    status: TurnStatus,
    context_reset: bool,
    delivery: TurnDelivery,
    /// The result's exec metadata when it is not the container's (a hook turn's, §7 step 8).
    exec_metadata: Option<Vec<gateway::TagSpec>>,
}

/// The session block of a follow-up turn's inputs file (§6.1). Bug 2 (§6.3): only a runsc seat sets
/// `reset_on_empty_reload`; every other seat keeps main's behaviour, and — since `false` is not
/// serialized — main's inputs bytes.
fn followup_session_inputs(
    config: &crate::home::MaxplayerConfig,
    record: &SessionRecord,
    n: u32,
    deadline: u64,
    agent_env_overrides: Vec<(String, String)>,
) -> orch::SessionInputs {
    orch::SessionInputs {
        session_protocol: session::SESSION_PROTOCOL,
        turn: n,
        resume_acp_session_id: record.acp_session_id.clone(),
        base_oid: record.base_oid.clone(),
        wrap_up_unix: session::wrap_up_at(deadline, config.sessions.wrap_up_secs),
        prompt_from_exchange: true,
        agent_env_overrides,
        reset_on_empty_reload: session::seat_runs_runsc(config.sandbox.as_ref()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn_no_sentinel(
        message: Option<String>,
        message_truncated: bool,
        outcome_authentic: bool,
        from_scratch: bool,
    ) -> ContainerDeliveryFailure {
        ContainerDeliveryFailure::NoSentinel {
            detail: "no execution observed".into(),
            last_agent_message: message,
            usage: None,
            wall_time_ms: 0,
            message_truncated,
            outcome_authentic,
            from_scratch,
            out_of_time: false,
        }
    }

    /// A reply cut the way the container cuts it: through the real `Phase1Outcome` bound.
    fn cut(message: String) -> String {
        let (cut, truncated) = super::container_delivery_tests::container_cut(&message);
        assert!(truncated, "harness check: the reply is over the outcome cap");
        cut
    }

    #[test]
    fn a_turn_whose_reply_was_cut_fails_delivery_not_no_sentinel() {
        let long = "é".repeat(3000);
        let replies = [
            (format!("{}\n{long}", crate::engine::INLINE_ANSWER_MARKER), TurnStatus::Done),
            (format!("{}\n{long}", session::NEEDS_INPUT_MARKER), TurnStatus::NeedsInput),
            (format!("partial work so far: {long}"), TurnStatus::OutOfTime),
        ];
        for (reply, status) in replies {
            let reply = cut(reply);
            assert_eq!(
                turn_failure(turn_no_sentinel(Some(reply.clone()), true, true, true), status, true),
                reply_too_long(),
                "{status:?}"
            );
            // Uncut and still refused: the gate refused its shape — unchanged.
            assert_eq!(
                turn_failure(turn_no_sentinel(Some(reply), false, true, true), status, true).code,
                ReasonCode::NoSentinel,
                "{status:?}"
            );
        }
        // An unmarked reply on a finished turn was never deliverable inline, cut or not.
        let unmarked = cut(format!("quota exceeded {long}"));
        assert_eq!(
            turn_failure(turn_no_sentinel(Some(unmarked), true, true, true), TurnStatus::Done, true).code,
            ReasonCode::NoSentinel
        );
        assert_eq!(
            turn_failure(turn_no_sentinel(None, true, true, true), TurnStatus::Done, true).code,
            ReasonCode::NoSentinel
        );
    }

    /// A follow-up the wrap-up cancel ended with nothing to deliver keeps `no_sentinel`
    /// (session-jobs §4) and tells the buyer that time ran out.
    #[test]
    fn an_empty_out_of_time_turn_tells_the_buyer_about_the_time() {
        let mut late = turn_no_sentinel(None, false, true, true);
        let ContainerDeliveryFailure::NoSentinel { out_of_time, .. } = &mut late else {
            unreachable!()
        };
        *out_of_time = true;
        // A cut partial reply is over the limit first, whatever ended the turn.
        let mut long = turn_no_sentinel(Some(cut("x".repeat(6000))), true, true, true);
        if let ContainerDeliveryFailure::NoSentinel { out_of_time, .. } = &mut long {
            *out_of_time = true;
        }
        assert_eq!(
            turn_failure(long, TurnStatus::OutOfTime, true),
            reply_too_long()
        );
        let failure = turn_failure(late, TurnStatus::OutOfTime, true);
        assert_eq!(failure.code, ReasonCode::NoSentinel);
        assert_eq!(failure.feedback, OUT_OF_TIME_FEEDBACK);
        assert_eq!(
            turn_failure(
                turn_no_sentinel(None, false, true, true),
                TurnStatus::Done,
                true
            )
            .feedback,
            NO_SENTINEL_FEEDBACK
        );
    }

    /// 0.8.2 soak: a hook's `cannot_deliver` reason reaches the buyer after the static text.
    #[test]
    fn a_declined_hook_turn_passes_the_hooks_reason_after_the_static_text() {
        let fid = "f".repeat(64);
        let failure = hook_declined("answer is 5950 bytes,\nover the 4076-byte inline cap");
        assert_eq!(failure.code, ReasonCode::DeliveryFailed);
        assert_eq!(
            failure.feedback, DELIVERY_FAILURE_FEEDBACK,
            "the static text still leads"
        );
        assert_eq!(
            turn_feedback_reason(failure.feedback, failure.said.as_deref(), None, &fid),
            format!(
                "{DELIVERY_FAILURE_FEEDBACK}; the seller's hook said: answer is 5950 bytes, over the \
                 4076-byte inline cap (follow-up {fid})"
            )
        );
        // A blank reason adds nothing; the sizes of a turn_too_large keep their place.
        assert_eq!(hook_declined(" \n ").said, None);
        assert_eq!(
            turn_feedback_reason("t", Some("s"), Some("needs 9 sealed bytes; limit 4"), &fid),
            format!("t; s (needs 9 sealed bytes; limit 4; follow-up {fid})")
        );
        assert_eq!(
            turn_feedback_reason("t", None, None, &fid),
            format!("t (follow-up {fid})")
        );
    }

    /// #1426 review H1/H2: only a turn the inline arm could have delivered is over-long; a planted
    /// outcome, a non-empty base, or a session that may not deliver inline keeps `no_sentinel`.
    #[test]
    fn a_cut_reply_on_a_turn_that_cannot_deliver_inline_stays_no_sentinel() {
        let reply = cut(format!("{}\n{}", crate::engine::INLINE_ANSWER_MARKER, "x".repeat(5000)));
        let refused = |authentic, from_scratch, inline_allowed| {
            turn_failure(
                turn_no_sentinel(Some(reply.clone()), true, authentic, from_scratch),
                TurnStatus::Done,
                inline_allowed,
            )
            .code
        };
        assert_eq!(refused(false, true, true), ReasonCode::NoSentinel, "planted outcome");
        assert_eq!(refused(true, false, true), ReasonCode::NoSentinel, "not from scratch");
        assert_eq!(refused(true, true, false), ReasonCode::NoSentinel, "inline not allowed");
        assert_eq!(refused(true, true, true), ReasonCode::DeliveryFailed);
    }

    /// #1426 review H2 / r2 M1: what the BUYER reads. An over-long reply names the limit; any other
    /// failure keeps its code's text, whatever its detail says — a container-written detail that
    /// copies the over-long wording cannot pick the buyer's text.
    #[test]
    fn the_buyer_reads_the_inline_limit_for_an_over_long_reply_and_only_for_one() {
        let too_long = reply_too_long();
        assert_eq!(too_long.code, ReasonCode::DeliveryFailed);
        assert_eq!(too_long.feedback, TURN_REPLY_TOO_LONG_FEEDBACK);
        for text in [TURN_REPLY_TOO_LONG_FEEDBACK, HOOK_TURN_REPLY_TOO_LONG_FEEDBACK] {
            assert!(text.contains(&format!("{INLINE_ANSWER_MAX_BYTES}-byte")), "{text}");
        }
        // A planted outcome (`push_failed`, `tampered`, ...) whose detail copies the wording.
        let spoofed = turn_failure(
            ContainerDeliveryFailure::Delivery(too_long.detail.clone()),
            TurnStatus::Done,
            false,
        );
        assert_eq!(spoofed.code, ReasonCode::DeliveryFailed);
        assert_eq!(spoofed.feedback, DELIVERY_FAILURE_FEEDBACK);
        let spoofed = turn_failure(
            ContainerDeliveryFailure::Delivery(TURN_REPLY_TOO_LONG_FEEDBACK.into()),
            TurnStatus::Done,
            true,
        );
        assert_eq!(spoofed.feedback, DELIVERY_FAILURE_FEEDBACK);
        // Every ordinary failure carries its code's own text.
        for code in [ReasonCode::ExecutionFailed, ReasonCode::NoSentinel, ReasonCode::TurnTooLarge] {
            assert_eq!(TurnFailure::from((code, too_long.detail.clone())).feedback, feedback_text(code));
        }
    }

    /// #1426 review r2 L1: a hook delivers inline or not at all, so its over-long follow-up does not
    /// suggest a file; nothing else changes on a hook seat.
    #[test]
    fn a_hook_seats_over_long_reply_suggests_no_file() {
        let hook = reply_too_long().on_hook_seat();
        assert_eq!(hook.feedback, HOOK_TURN_REPLY_TOO_LONG_FEEDBACK);
        assert_eq!(hook.code, ReasonCode::DeliveryFailed);
        assert!(!HOOK_TURN_REPLY_TOO_LONG_FEEDBACK.contains("file"));
        assert!(TURN_REPLY_TOO_LONG_FEEDBACK.contains("file"));
        let other = TurnFailure::from((ReasonCode::DeliveryFailed, "x".into()));
        assert_eq!(other.clone().on_hook_seat(), other);
    }

    /// Bug 2 (Petar 15:33): the empty-reload reset is requested ONLY by a runsc seat. Every other seat
    /// writes `reset_on_empty_reload = false`, which is not serialized: its follow-up inputs JSON
    /// carries no new key, exactly as on main.
    #[test]
    fn followup_inputs_request_the_empty_reload_reset_only_on_runsc() {
        use crate::home::{SandboxConfig, SandboxMode};
        let record = SessionRecord {
            job_id: "j".into(),
            buyer_pubkey: "b".into(),
            container: "c".into(),
            holder: None,
            holder_started_at: None,
            image_id: String::new(),
            orchestrator_version: String::new(),
            acp_session_id: Some("acp-1".into()),
            harness: "claude".into(),
            model: None,
            turn: 1,
            last_turn_at: 0,
            disk_bytes: 0,
            state: SessionState::Parked,
            proxy_host: None,
            base_oid: Some("0".repeat(40)),
            holder_egress_dev: None,
            holder_classifier: None,
            holder_proxy_ports: None,
            kind: crate::session::SessionKind::Container,
        };
        let mut config = crate::home::MaxplayerConfig::default();
        config.sessions.enabled = Some(true);
        let docker = SandboxConfig {
            mode: SandboxMode::Docker,
            ..Default::default()
        };
        config.sandbox = Some(SandboxConfig {
            runtime: Some("runsc".into()),
            ..docker.clone()
        });
        let runsc = followup_session_inputs(&config, &record, 2, 0, Vec::new());
        assert!(runsc.reset_on_empty_reload);
        assert!(
            serde_json::to_string(&runsc)
                .unwrap()
                .contains("reset_on_empty_reload")
        );
        for (label, sandbox) in [
            (
                "runtime unset",
                Some(SandboxConfig {
                    runtime: None,
                    ..docker.clone()
                }),
            ),
            (
                "runtime runc",
                Some(SandboxConfig {
                    runtime: Some("runc".into()),
                    ..docker.clone()
                }),
            ),
            (
                "launcher",
                Some(SandboxConfig {
                    mode: SandboxMode::Launcher,
                    runtime: Some("runsc".into()),
                    ..Default::default()
                }),
            ),
            ("no sandbox", None),
        ] {
            config.sandbox = sandbox;
            let inputs = followup_session_inputs(&config, &record, 2, 0, Vec::new());
            assert!(!inputs.reset_on_empty_reload, "{label}");
            let json = serde_json::to_string(&inputs).unwrap();
            assert!(
                !json.contains("reset_on_empty_reload"),
                "{label}: main's bytes: {json}"
            );
            assert_eq!(inputs.resume_acp_session_id.as_deref(), Some("acp-1"));
        }
    }

    fn exchange(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mx-session-release-{tag}-{}", std::process::id()));
        orch::create_exchange_dir(&dir).expect("exchange dir");
        dir
    }

    fn files_contain(dir: &std::path::Path, needle: &str) -> bool {
        std::fs::read_dir(dir)
            .expect("read dir")
            .flatten()
            .any(|entry| {
                std::fs::read(entry.path())
                    .map(|bytes| String::from_utf8_lossy(&bytes).contains(needle))
                    .unwrap_or(false)
            })
    }

    /// #1349: an oversized follow-up is a typed refusal with sizes and advice, never the generic
    /// execution failure, and it does not count against the seller.
    #[test]
    fn turn_too_large_is_a_visible_refusal() {
        assert_eq!(ReasonCode::TurnTooLarge.as_str(), "turn_too_large");
        assert_eq!(refusal_status(ReasonCode::TurnTooLarge), Some("refusal"));
        assert_eq!(refusal_status(ReasonCode::SessionExpired), Some("refusal"));
        assert_eq!(refusal_status(ReasonCode::ExecutionFailed), None);
        let text = feedback_text(ReasonCode::TurnTooLarge);
        assert_ne!(text, EXEC_FAILURE_FEEDBACK);
        assert!(
            text.contains("too large") && text.contains("post a new job"),
            "{text}"
        );
    }

    /// Only the sizes `too_large` builds reach the buyer; any other detail stays in the log.
    #[test]
    fn only_too_large_sizes_reach_the_buyer() {
        let (code, detail) = too_large(65_971, 65_408);
        assert_eq!(
            buyer_sizes(code, &detail),
            Some("needs 65971 sealed bytes; limit 65408")
        );
        assert_eq!(buyer_sizes(ReasonCode::ExecutionFailed, &detail), None);
        for leaked in [
            "needs 1 sealed bytes; limit 2 and the buyer said hi",
            "needs hi sealed bytes; limit 2",
            "needs  sealed bytes; limit 2",
            "the buyer's text",
            "",
        ] {
            assert_eq!(
                buyer_sizes(ReasonCode::TurnTooLarge, leaked),
                None,
                "{leaked}"
            );
        }
    }

    /// #1465 H2 (container half): a drain-deferred review writes `abort` so the container stops
    /// waiting, never the buyer's text, and the verdict stays `Defer` (no failure to publish).
    #[tokio::test]
    async fn a_drained_review_aborts_the_container_and_defers_the_turn() {
        let dir = exchange("deferred");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut gate = ReleaseGate::new(rx);
        let _ = tx.send(Release::Defer);
        gate.poll(&dir, "nonce-1", "job").await;
        assert!(dir.join(orch::SESSION_ABORT_FILE).exists());
        assert!(!dir.join(orch::SESSION_PROMPT_FILE).exists());
        assert!(matches!(gate.verdict, Some(Release::Defer)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Failure test 5 (host half): a refused review writes `abort` and never the buyer's text;
    /// nothing at all is written before the verdict arrives.
    #[tokio::test]
    async fn review_refusal_never_writes_the_buyer_text_into_the_exchange_dir() {
        let dir = exchange("refused");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut gate = ReleaseGate::new(rx);
        gate.poll(&dir, "nonce-1", "job").await;
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "nothing before the verdict"
        );
        let _ = tx.send(Release::Abort((ReasonCode::ExecutionFailed, "review refused".to_owned()).into()));
        gate.poll(&dir, "nonce-1", "job").await;
        assert!(dir.join(orch::SESSION_ABORT_FILE).exists());
        assert!(!dir.join(orch::SESSION_PROMPT_FILE).exists());
        assert!(!files_contain(&dir, "SECRET BUYER TEXT"));
        assert!(matches!(gate.verdict, Some(Release::Abort(_))));
        assert_eq!(
            orch::await_session_release(
                &dir,
                "nonce-1",
                Duration::from_secs(1),
                Duration::from_millis(10)
            )
            .unwrap(),
            orch::SessionRelease::Abort
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A passed review releases the prompt exactly once; a later poll writes nothing more.
    #[tokio::test]
    async fn passed_review_releases_the_prompt_once() {
        let dir = exchange("passed");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut gate = ReleaseGate::new(rx);
        let prompt = orch::SessionPrompt {
            nonce: "nonce-2".into(),
            prompt: "SECRET BUYER TEXT".into(),
            reset_prompt: "reset".into(),
        };
        let _ = tx.send(Release::Prompt(prompt.clone()));
        gate.poll(&dir, "nonce-2", "job").await;
        assert!(dir.join(orch::SESSION_PROMPT_FILE).exists());
        assert!(!dir.join(orch::SESSION_ABORT_FILE).exists());
        assert_eq!(
            orch::await_session_release(
                &dir,
                "nonce-2",
                Duration::from_secs(1),
                Duration::from_millis(10)
            )
            .unwrap(),
            orch::SessionRelease::Prompt(prompt)
        );
        gate.poll(&dir, "nonce-2", "job").await;
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "released once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Field case 2026-11-04 (runsc Claude seats): turn 2 ran in a NEW conversation that never saw
    /// turn 1's ANSWER JOBS rule, the agent answered unmarked, and the strict gate refused it
    /// `no_sentinel`. Every turn n >= 2 prompt (follow-up AND context reset) must restate the rule,
    /// word for word from the turn-1 source, whenever the turn's delivery gate allows inline.
    #[test]
    fn every_session_turn_prompt_restates_the_answer_rule_when_inline_is_allowed() {
        let rule = crate::seller_exec::inline_answer_rule();
        let (followup, reset) =
            turn_prompts("What is 2+2?", "The conversation could not be reloaded.", true);
        let section = session::prompt_session_section();
        // Exact bytes: the buyer's text (or the reset history) FIRST, then the shared rule, then
        // the needs-input section, and nothing else. A `contains` check would still pass with the
        // rule reordered, wrapped in text that neutralizes it, or followed by extra prose.
        assert_eq!(followup, format!("What is 2+2?\n\n{rule}\n\n{section}"));
        assert_eq!(
            reset,
            format!("The conversation could not be reloaded.\n{rule}\n\n{section}")
        );
        for (name, prompt) in [("follow-up", &followup), ("reset", &reset)] {
            assert!(
                prompt.contains(crate::engine::INLINE_ANSWER_MARKER),
                "{name} prompt never names the marker"
            );
        }
        // Turn 1 states the very same text, so the two cannot drift.
        let turn_one =
            crate::seller_exec::compose_agent_prompt("t", "r", 1_000, None, None, true, false);
        assert!(turn_one.contains(&rule), "turn-1 prompt no longer uses the shared rule");
    }

    /// The rule follows the delivery gate: a git-only buyer (or a contribution) is never told to
    /// answer inline, because the gate would refuse that answer and strike the harness for it.
    #[test]
    fn session_turn_prompts_omit_the_answer_rule_when_inline_is_not_allowed() {
        let (followup, reset) = turn_prompts("do it", "history", false);
        for prompt in [&followup, &reset] {
            assert!(!prompt.contains("ANSWER JOBS"));
            assert!(!prompt.contains(crate::engine::INLINE_ANSWER_MARKER));
            assert!(prompt.contains(&session::prompt_session_section()));
        }
        assert_eq!(followup, format!("do it\n\n{}", session::prompt_session_section()));
        assert_eq!(reset, format!("history\n{}", session::prompt_session_section()));
    }

    /// The gate stays strict: the fix is in the prompt, never in what the gate accepts. An unmarked
    /// answer with no files is still refused; one that follows the restated rule is delivered.
    #[test]
    fn the_session_turn_gate_still_refuses_an_unmarked_answer() {
        assert_eq!(
            session::session_delivery_content(false, TurnStatus::Done, "4"),
            None,
            "an unmarked, file-less turn must stay refused (no_sentinel)"
        );
        let marked = format!("{}\n4", crate::engine::INLINE_ANSWER_MARKER);
        assert!(matches!(
            session::session_delivery_content(false, TurnStatus::Done, &marked),
            Some(session::SessionDelivery::Inline(_))
        ));
    }

    /// A review task that dies without a verdict withholds the prompt.
    #[tokio::test]
    async fn a_lost_review_withholds_the_prompt() {
        let dir = exchange("lost");
        let (tx, rx) = tokio::sync::oneshot::channel::<Release>();
        let mut gate = ReleaseGate::new(rx);
        drop(tx);
        gate.poll(&dir, "nonce-3", "job").await;
        assert!(dir.join(orch::SESSION_ABORT_FILE).exists());
        assert!(!dir.join(orch::SESSION_PROMPT_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
    // ---- follow-up review retry (#1465) ----

    type Answer = Result<Option<String>, String>;

    /// A scripted review: each call pops the next answer and counts the calls.
    fn scripted(
        answers: Vec<Answer>,
    ) -> (
        std::rc::Rc<std::cell::Cell<u32>>,
        impl FnMut() -> std::future::Ready<Answer>,
    ) {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let seen = calls.clone();
        let mut answers = std::collections::VecDeque::from(answers);
        (calls, move || {
            seen.set(seen.get() + 1);
            std::future::ready(answers.pop_front().expect("no scripted answer left"))
        })
    }

    /// A test clock: a fixed base plus the paused tokio clock's elapsed seconds plus `jump` (a host
    /// that slept), so backoff sleeps and timeouts move it deterministically.
    fn test_clock(jump: std::rc::Rc<std::cell::Cell<i64>>) -> (u64, impl Fn() -> i64) {
        let base: i64 = 1_000_000;
        let start = tokio::time::Instant::now();
        (u64::try_from(base).unwrap(), move || {
            base + i64::try_from(start.elapsed().as_secs()).unwrap() + jump.get()
        })
    }

    /// A drain requested while a passing attempt resolves (inside one drain poll) still wins: no
    /// turn starts while the seller drains (advisor-2, #1465 round 2, N1).
    #[tokio::test(start_paused = true)]
    async fn followup_review_pass_racing_a_drain_is_drained() {
        let drain = shutdown::DrainSignal::new();
        let (base, now) = test_clock(Default::default());
        let signal = drain.clone();
        let records = std::cell::Cell::new(0u32);
        let verdict = followup_review_with_retry(
            "job",
            "fid",
            base + 600,
            &drain,
            now,
            |_| records.set(records.get() + 1),
            || {
                signal.request("test");
                async { Ok(Some("verdict".to_owned())) }
            },
        )
        .await;
        assert_eq!(verdict, FollowupReview::Drained);
        assert_eq!(records.get(), 1, "the finished attempt is still written");
    }

    /// A follow-up withheld before any attempt is written to the review status too (advisor-2,
    /// #1465 round 2, L2), and the buyer is told it could not be reviewed.
    #[test]
    fn a_follow_up_withheld_before_review_is_recorded() {
        let written = std::cell::RefCell::new(Vec::new());
        let verdict = withheld_without_review(
            "job",
            "fid",
            |result| written.borrow_mut().push(result.clone()),
            "private follow-up review unavailable; withheld".into(),
        );
        assert_eq!(
            verdict,
            FollowupReview::Failed("private follow-up review unavailable; withheld".into())
        );
        assert_eq!(
            written.into_inner(),
            vec![Err("private follow-up review unavailable; withheld".to_owned())]
        );
        assert_eq!(
            followup_review_failure("private follow-up review unavailable; withheld").feedback,
            REVIEW_UNAVAILABLE_FEEDBACK
        );
    }

    /// Instinct's rc5 report: the relay was "not connected" for a few seconds after the host woke,
    /// and the one review attempt withheld turn 2 for good. Now it is asked again with backoff.
    #[tokio::test(start_paused = true)]
    async fn followup_review_retries_a_relay_that_is_not_connected_yet() {
        let drain = shutdown::DrainSignal::new();
        let (base, now) = test_clock(Default::default());
        let (calls, review) = scripted(vec![
            Err("review: relay refused the review request: relay not connected".into()),
            Err("review: timeout".into()),
            Ok(Some("verdict".into())),
        ]);
        let records = std::cell::Cell::new(0u32);
        let started = tokio::time::Instant::now();
        let verdict = followup_review_with_retry(
            "job", "fid", base + 600, &drain, now, |_| records.set(records.get() + 1), review,
        )
        .await;
        assert_eq!(verdict, FollowupReview::Passed);
        assert_eq!(calls.get(), 3, "two availability errors, then the pass");
        assert_eq!(records.get(), 3, "every attempt is written to the review status");
        assert_eq!(started.elapsed(), Duration::from_secs(15), "5 s then 10 s of backoff");
    }

    /// A refusal cannot change by waiting: one attempt, and the buyer reads that it was refused,
    /// never the raw error.
    #[tokio::test(start_paused = true)]
    async fn followup_review_refusal_is_not_retried_and_says_refused() {
        let drain = shutdown::DrainSignal::new();
        let (base, now) = test_clock(Default::default());
        let refusal = "review: permanent input error (invalid_subject); retrying unchanged input cannot help";
        let (calls, review) = scripted(vec![Err(refusal.into())]);
        let verdict =
            followup_review_with_retry("job", "fid", base + 600, &drain, now, |_| {}, review).await;
        assert_eq!(verdict, FollowupReview::Failed(refusal.to_owned()));
        assert_eq!(calls.get(), 1);
        let failure = followup_review_failure(refusal);
        assert_eq!(failure.feedback, REVIEW_REFUSED_FEEDBACK);
        assert_eq!(failure.code, ReasonCode::ExecutionFailed);
        assert!(failure.detail.contains(refusal), "the cause stays in the log: {failure:?}");
    }

    /// No retry fits before the usable deadline: one attempt, and the buyer is NOT told the review
    /// refused the turn.
    #[tokio::test(start_paused = true)]
    async fn followup_review_unavailable_near_the_deadline_does_not_claim_a_refusal() {
        let drain = shutdown::DrainSignal::new();
        let (base, now) = test_clock(Default::default());
        let error = "review: relay refused the review request: relay not connected";
        let (calls, review) = scripted(vec![Err(error.into())]);
        // 32 s left: 5 s of backoff plus the 30 s margin does not fit.
        let verdict =
            followup_review_with_retry("job", "fid", base + 32, &drain, now, |_| {}, review).await;
        assert_eq!(verdict, FollowupReview::Failed(error.to_owned()));
        assert_eq!(calls.get(), 1);
        let failure = followup_review_failure(error);
        assert_eq!(failure.feedback, REVIEW_UNAVAILABLE_FEEDBACK);
        assert!(!failure.feedback.contains("not connected"), "no raw error for the buyer");
    }

    /// A drain requested before the review starts: nothing is asked and nothing is recorded.
    #[tokio::test(start_paused = true)]
    async fn followup_review_does_not_start_while_draining() {
        let drain = shutdown::DrainSignal::new();
        drain.request("test");
        let (base, now) = test_clock(Default::default());
        let (calls, review) = scripted(vec![]);
        let records = std::cell::Cell::new(0u32);
        let verdict = followup_review_with_retry(
            "job", "fid", base + 600, &drain, now, |_| records.set(records.get() + 1), review,
        )
        .await;
        assert_eq!(verdict, FollowupReview::Drained);
        assert_eq!((calls.get(), records.get()), (0, 0));
    }

    /// A drain during the backoff ends the retry within a poll, as `Drained` (not a failure).
    #[tokio::test(start_paused = true)]
    async fn followup_review_backoff_ends_on_drain() {
        let drain = shutdown::DrainSignal::new();
        let (base, now) = test_clock(Default::default());
        let (calls, review) = scripted(vec![Err("review: timeout".into()), Ok(Some("late".into()))]);
        let later = drain.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            later.request("test");
        });
        let started = tokio::time::Instant::now();
        let verdict =
            followup_review_with_retry("job", "fid", base + 600, &drain, now, |_| {}, review).await;
        assert_eq!(verdict, FollowupReview::Drained);
        assert_eq!(calls.get(), 1);
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }

    /// A drain during an attempt in flight ends it at once instead of waiting out the review's own
    /// timeout; nothing is recorded for the dropped attempt.
    #[tokio::test(start_paused = true)]
    async fn followup_review_attempt_in_flight_ends_on_drain() {
        let drain = shutdown::DrainSignal::new();
        let (base, now) = test_clock(Default::default());
        let later = drain.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            later.request("test");
        });
        let records = std::cell::Cell::new(0u32);
        let started = tokio::time::Instant::now();
        let verdict = followup_review_with_retry(
            "job",
            "fid",
            base + 600,
            &drain,
            now,
            |_| records.set(records.get() + 1),
            std::future::pending::<Answer>,
        )
        .await;
        assert_eq!(verdict, FollowupReview::Drained);
        assert_eq!(records.get(), 0);
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    }

    /// An attempt that hangs is cut off at the usable deadline's margin, then no retry fits.
    #[tokio::test(start_paused = true)]
    async fn followup_review_attempt_is_cut_off_at_the_margin() {
        let drain = shutdown::DrainSignal::new();
        let (base, now) = test_clock(Default::default());
        let started = tokio::time::Instant::now();
        let verdict = followup_review_with_retry(
            "job",
            "fid",
            base + 40,
            &drain,
            now,
            |_| {},
            std::future::pending::<Answer>,
        )
        .await;
        assert_eq!(
            verdict,
            FollowupReview::Failed(FOLLOWUP_REVIEW_DEADLINE_TIMEOUT.to_owned())
        );
        assert_eq!(started.elapsed(), Duration::from_secs(10), "40 s less the 30 s margin");
    }

    /// The host slept while the attempt was in flight: its pass lands inside the margin, so the
    /// turn is not released into a deadline it can no longer use (turn 1's rule).
    #[tokio::test(start_paused = true)]
    async fn followup_review_pass_inside_the_margin_is_a_timeout() {
        let drain = shutdown::DrainSignal::new();
        let jump = std::rc::Rc::new(std::cell::Cell::new(0i64));
        let (base, now) = test_clock(jump.clone());
        let calls = std::cell::Cell::new(0u32);
        let verdict = followup_review_with_retry("job", "fid", base + 45, &drain, now, |_| {}, || {
            calls.set(calls.get() + 1);
            jump.set(jump.get() + 20);
            std::future::ready(Ok(Some("verdict".to_owned())))
        })
        .await;
        assert_eq!(
            verdict,
            FollowupReview::Failed(FOLLOWUP_REVIEW_PASSED_TOO_LATE.to_owned())
        );
        assert_eq!(calls.get(), 1);
    }
}
