//! `get_job.settlement`: who settles a delivery and where it stands, in one machine-readable object.
//!
//! Why it exists: `get_job wait_for=result` returns the moment the result event lands, a few
//! seconds BEFORE the delivery watcher ([`super::settle_awarded`]) has accepted, paid and
//! materialized it. At that instant the response showed `reservation_state: reserved`,
//! `awarded_delivery_pending: true` and (on a session job) `uncollected_turn: 1`, and nothing said
//! the daemon was already settling it, so a buyer agent asked its human "collect and close the
//! job?" about a job the daemon paid seconds later. This object says it outright.
//!
//! Read-only, and NEVER a money input: it reports the reservation ledger, the free-collect record,
//! the last refused settle ([`super::BuyerContext::settle_failures`]) and the review hold the
//! watcher itself honours. Nothing reads it back to decide anything.
use super::*;
use reservations::ReservationState;

/// The daemon settles this on its own (the delivery watcher covers it).
pub(super) const MODE_AUTO: &str = "auto";
/// The daemon does NOT settle this on its own: an explicit `collect` does.
pub(super) const MODE_MANUAL: &str = "manual";

/// Everything the hint is derived from, gathered by [`facts`]. Pure data so [`hint`] is testable
/// without a relay, a wallet or a daemon.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Facts {
    /// A local award row exists (written only once the 3405 is public).
    pub awarded: bool,
    /// The job's reservation row; `None` = no row.
    pub reservation: Option<ReservationState>,
    /// A free collect record exists (`collects/<job_id>.json`).
    pub free_collected: bool,
    /// The awarded seller delivered (`awarded_delivery_pending`) or an accept-bind already exists.
    pub delivered: bool,
    /// `results/<job_id>` when that directory exists.
    pub results_path: Option<String>,
    /// The last refused settle of the job (watcher or `collect`), cleared by a successful one.
    pub failure: Option<String>,
    /// The review hold the watcher skips on: `(state, detail)` from `review-job-status`.
    pub review_hold: Option<(String, String)>,
    /// When the watcher retries a throttled hold on its own ([`throttle_retry_at`]).
    pub review_retry_at: Option<u64>,
    /// The newest session turn row, when sessions are enabled and a follow-up exists.
    pub latest_turn: Option<Turn>,
    /// Why the awarded seller failed turn 1 (`code: text`), from its feedback; read only for a
    /// released job.
    pub seller_failure: Option<String>,
}

/// A session turn ≥ 2 as the hint needs it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Turn {
    pub turn: u32,
    /// The `session_turns.state`: pending | sent | delivered | collected | refused | no_response.
    pub state: String,
    pub failure: Option<String>,
    /// `results/<job_id>-t<n>` when that directory exists.
    pub results_path: Option<String>,
    /// The turn's price is still held (reserved, or a free turn): inside the watcher's work set
    /// (`BuyerStore::unsettled_turn_job_ids`, per row `session_reply::turn_funds_held`).
    pub funds_held: bool,
    /// The review hold the watcher's turn pass skips on ([`turn_review_hold`]).
    pub review_hold: Option<(String, String)>,
    /// When the watcher retries a throttled turn hold on its own ([`throttle_retry_at`]).
    pub review_retry_at: Option<u64>,
    /// Why the seller refused or failed this turn (`code: text`), from its feedback.
    pub seller_failure: Option<String>,
}

fn body(
    mode: &str,
    state: &str,
    turn: u32,
    results_path: Option<&str>,
    error: Option<&str>,
    note: String,
) -> Value {
    let mut value = json!({ "mode": mode, "state": state, "turn": turn, "note": note });
    if let Some(path) = results_path {
        value["results_path"] = json!(path);
    }
    if let Some(error) = error {
        value["error"] = json!(error);
    }
    value
}

fn review_failure(turn: u32, state: &str, detail: &str, note: String) -> Value {
    let mut value = body(MODE_AUTO, "failed", turn, None, Some(detail), note);
    if let Some(issues) = crate::review::files::issues(state, detail, turn) {
        value["file_issues"] = issues;
    }
    value
}

// The in-memory settle failure can outlive the status file. Only unwrap
// known local error prefixes, never search arbitrary seller text for paths.
fn recorded_review(turn: u32, error: &str) -> Option<Value> {
    let detail = error.strip_prefix("collect: ").unwrap_or(error);
    let detail = detail.strip_prefix("job lifecycle input: ").unwrap_or(detail);
    let state = if detail.starts_with(crate::review::VERDICT_REFUSED_PREFIX) {
        "policy_refused"
    } else if crate::review::permanent_error(detail) {
        "input_refused"
    } else {
        return None;
    };
    let note = if turn == 1 {
        review_note(state, detail)
    } else {
        format!("Turn {turn} was refused. Later turns have no verdict override; leave this delivery unsettled.")
    };
    let mut value = review_failure(turn, state, detail, note);
    value["error"] = json!(error);
    Some(value)
}

const NOT_A_HUMAN_DECISION: &str =
    "Do not ask the human whether to collect: paying was decided when the claim was awarded.";

/// The `settlement` object for one job. See the `get_job` tool description for the contract.
pub(super) fn hint(f: &Facts) -> Value {
    let retry = DELIVERY_RECHECK_INTERVAL.as_secs();
    let settled = f.free_collected || f.reservation == Some(ReservationState::Spent);
    if settled {
        if let Some(turn) = f.latest_turn.as_ref().filter(|t| t.turn >= 2) {
            return turn_hint(turn);
        }
        return settled_turn_one(f);
    }
    if !f.awarded {
        if f.reservation == Some(ReservationState::Released) {
            return released(f.seller_failure.as_deref());
        }
        return body(
            MODE_AUTO,
            "none",
            1,
            None,
            None,
            "Nothing to settle yet: no award is committed. The daemon auto-awards a payable claim, \
             then settles the delivery on its own; poll get_job."
                .to_owned(),
        );
    }
    match f.reservation {
        Some(ReservationState::Released) => released(f.seller_failure.as_deref()),
        // The watcher's work set is awards JOIN reservations WHERE state='reserved'
        // (`BuyerStore::awarded_unsettled_job_ids`): an award with no reservation row is outside it.
        None if f.delivered => body(
            MODE_MANUAL,
            "collect_required",
            1,
            None,
            None,
            format!(
                "Delivered, but the daemon holds no reservation for this award, so its delivery \
                 watcher does not settle it. Call collect for this job yourself. \
                 {NOT_A_HUMAN_DECISION}"
            ),
        ),
        None => body(
            MODE_MANUAL,
            "awaiting_delivery",
            1,
            None,
            None,
            "Awarded, but the daemon holds no reservation for this award, so its delivery watcher \
             will not settle it: once get_job shows the delivery, call collect."
                .to_owned(),
        ),
        // Returned above; kept total so a refactor can never panic the daemon here.
        Some(ReservationState::Spent) => settled_turn_one(f),
        Some(ReservationState::Reserved) => {
            // The review hold first: it is the gate the watcher acts on. A throttled settle also
            // leaves a refusal (its own error), which must not turn "settling" into "failed".
            if let Some((state, detail)) = f.review_hold.as_ref() {
                if state == "pending" {
                    return body(
                        MODE_AUTO,
                        "settling",
                        1,
                        None,
                        None,
                        format!(
                            "Delivered; the delivery review is in flight. The daemon settles it on \
                             its own once the review passes (on its next pass, within {retry}s). \
                             Re-check with get_job shortly. {NOT_A_HUMAN_DECISION}"
                        ),
                    );
                }
                if let Some(at) = f.review_retry_at {
                    return body(
                        MODE_AUTO,
                        "settling",
                        1,
                        None,
                        Some(detail),
                        throttle_note(at, ""),
                    );
                }
                return review_failure(1, state, detail, review_note(state, detail));
            }
            if let Some(error) = f.failure.as_deref() {
                // #1122: a signed verdict refusal is deterministic; "retry now" would mislead.
                if let Some(review) = recorded_review(1, error) {
                    return review;
                }
                // The sweep reads the relay for every awarded job, delivered or not. A read that
                // failed before any delivery settled nothing and refused nothing.
                if !f.delivered && relay_read_failed(error) {
                    return body(
                        MODE_AUTO,
                        "awaiting_delivery",
                        1,
                        None,
                        Some(error),
                        format!(
                            "Awarded; waiting for the seller's delivery. The daemon's last check \
                             for it could not read the job's history (see error). That is not a job \
                             failure: do not post the job again. The daemon checks again on each \
                             new relay event and at least every {retry}s, and settles the delivery \
                             on its own when it lands; collect is not needed."
                        ),
                    );
                }
                return body(
                    MODE_AUTO,
                    "failed",
                    1,
                    None,
                    Some(error),
                    format!(
                        "The daemon's last attempt to settle this delivery was refused (see \
                         error). It retries on each new relay event and at least every {retry}s. \
                         Call collect to retry now and read the full refusal; collect never pays \
                         twice. If it keeps failing, read the maxplayer-debug-buying skill."
                    ),
                );
            }
            if f.delivered {
                return body(
                    MODE_AUTO,
                    "settling",
                    1,
                    None,
                    None,
                    format!(
                        "Delivered. The buyer daemon is settling this on its own (accept, verify, \
                         pay; a git delivery stays in the buyer store), normally within seconds of the \
                         delivery. Re-check with get_job shortly; collect is not needed. \
                         {NOT_A_HUMAN_DECISION}"
                    ),
                );
            }
            body(
                MODE_AUTO,
                "awaiting_delivery",
                1,
                None,
                None,
                "Awarded; waiting for the seller's delivery. The daemon settles it on its own when \
                 it lands (poll get_job wait_for=result); collect is not needed."
                    .to_owned(),
            )
        }
    }
}

/// The note for a delivery (turn 1 or `collect_args` = " with turn=<n>") whose review the reviewer
/// throttled and the watcher will retry on its own at or after `at`.
fn throttle_note(at: u64, collect_args: &str) -> String {
    format!(
        "The reviewer throttled this delivery review (see error: this buyer key's review limit for \
         the minute was used up, its queue was full, or the request went stale). Nothing was \
         reviewed or paid. The daemon retries it on its own, not before unix time {at}, backing \
         off for at most {} tries; nothing to do. A collect{collect_args} retries at once, but \
         every review request counts against the same limit, so do not repeat it in a loop. \
         {NOT_A_HUMAN_DECISION}",
        THROTTLE_RETRY_DELAYS_SECS.len()
    )
}

/// How long the delivery watcher waits after a throttled review (its status file's
/// `updated_unix`) before its own next try, per try. The first wait outlasts the reviewer's fixed
/// 60 s per-requester window; the sweep runs every [`DELIVERY_RECHECK_INTERVAL`], so a try lands on
/// the first pass after it is due. After the last entry the watcher stops and `collect` is the
/// way to retry, as for every other review error.
pub(super) const THROTTLE_RETRY_DELAYS_SECS: [u64; 6] = [65, 120, 240, 480, 600, 600];
/// At most this many of the watcher's throttle retries start in any 60 s, across every job and
/// turn, so a batch of throttled deliveries (each one more request on the same buyer key) does not
/// use up the reviewer's per-key window again all at once.
pub(super) const THROTTLE_RETRIES_PER_MINUTE: u32 = 5;

/// The watcher's throttle-retry bookkeeping: per held review (keyed by the result event the review
/// is about, so a replacement delivery starts fresh) the tries taken and when the last one started,
/// and the start times of the retries in the last 60 s (the per-minute budget, a sliding window).
#[derive(Debug, Default)]
pub(super) struct ThrottleRetries {
    tries: BTreeMap<String, (u32, u64)>,
    recent: std::collections::VecDeque<u64>,
}

impl ThrottleRetries {
    /// When the next try of `event`'s throttled review is due, or `None` once every try is used.
    /// The backoff runs from the later of the status file's `updated_unix` and the last try's
    /// start: a try that fails before it reaches the reviewer leaves `updated_unix` unchanged, and
    /// must still wait out its full delay.
    fn due_at(&self, event: &str, updated_unix: u64) -> Option<u64> {
        let (tries, last_taken) = self.tries.get(event).copied().unwrap_or((0, 0));
        THROTTLE_RETRY_DELAYS_SECS
            .get(tries as usize)
            .map(|delay| updated_unix.max(last_taken).saturating_add(*delay))
    }

    /// Tries already taken for `event`.
    #[cfg(test)]
    pub(super) fn tries(&self, event: &str) -> u32 {
        self.tries.get(event).map_or(0, |(tries, _)| *tries)
    }

    /// Move every try's start `secs` into the past and empty the minute's budget, as if that much
    /// time had passed (tests age the status file the same way).
    #[cfg(test)]
    pub(super) fn rewind(&mut self, secs: u64) {
        for (_, last_taken) in self.tries.values_mut() {
            *last_taken = last_taken.saturating_sub(secs);
        }
        self.recent.clear();
    }

    /// Whether [`Self::take`] would take a try now (due, and room in the minute's budget), without
    /// taking it.
    fn would_take(&self, event: &str, updated_unix: u64, now: u64) -> bool {
        self.due_at(event, updated_unix)
            .is_some_and(|due| now >= due)
            && self
                .recent
                .iter()
                .filter(|&&started| started <= now && now - started < 60)
                .count()
                < THROTTLE_RETRIES_PER_MINUTE as usize
    }

    /// Take one try now if it is due and fewer than [`THROTTLE_RETRIES_PER_MINUTE`] retries
    /// started in the last 60 s; returns the try's number (1-based). Counts it, so a failed try
    /// backs off further.
    fn take(&mut self, event: &str, updated_unix: u64, now: u64) -> Option<u32> {
        if now < self.due_at(event, updated_unix)? {
            return None;
        }
        // A start in the future (the clock stepped back) no longer counts either, so a backward
        // step cannot block retries until the clock catches up.
        self.recent
            .retain(|&started| started <= now && now - started < 60);
        if self.recent.len() >= THROTTLE_RETRIES_PER_MINUTE as usize {
            return None;
        }
        self.recent.push_back(now);
        let entry = self.tries.entry(event.to_owned()).or_default();
        entry.0 += 1;
        entry.1 = now;
        Some(entry.0)
    }
}

/// The review hold the watcher read before it waited for the money lock.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct HoldSeen {
    event: String,
    state: String,
    detail: String,
    updated_unix: u64,
}

impl HoldSeen {
    pub(super) fn of(status: &crate::review::state::Status) -> Self {
        Self {
            event: status.subject.event.clone(),
            state: status.state.clone(),
            detail: status.detail.clone(),
            updated_unix: status.updated_unix,
        }
    }
}

/// Re-read under the money lock: true when the watcher may settle, i.e. there is no hold now, or
/// it is the very one the watcher read (and let through) before waiting for the lock. A hold
/// written meanwhile (a concurrent `collect` re-ran the review) waits for the next pass.
pub(super) fn hold_unchanged(
    now: Result<Option<crate::review::state::Status>, String>,
    seen: Option<&HoldSeen>,
) -> bool {
    match now {
        Ok(None) => true,
        Ok(Some(status)) => seen == Some(&HoldSeen::of(&status)),
        Err(_) => false,
    }
}

fn throttled_hold(status: &crate::review::state::Status) -> bool {
    status.state == "error" && crate::review::throttled(&status.detail)
}

/// When the watcher will retry this held review on its own: `Some` only for a reviewer throttle
/// with tries left. Shared by the hint and [`take_throttle_retry`].
pub(super) fn throttle_retry_at(
    context: &BuyerContext,
    status: &crate::review::state::Status,
) -> Option<u64> {
    if !throttled_hold(status) {
        return None;
    }
    context
        .throttle_retries
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .due_at(&status.subject.event, status.updated_unix)
}

/// Whether the watcher's next throttle try for this hold is due now and fits the minute's budget,
/// without taking it ([`take_throttle_retry`] takes it under the money lock).
pub(super) fn throttle_retry_due(
    context: &BuyerContext,
    status: &crate::review::state::Status,
) -> bool {
    throttled_hold(status)
        && context
            .throttle_retries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .would_take(
                &status.subject.event,
                status.updated_unix,
                now_unix().max(0) as u64,
            )
}

/// How long the delivery watcher may go without starting or finishing a settle pass before
/// `get_job` stops leaving a throttle to it. Generous: a sweep runs every 60 s, one pass can wait out
/// several review timeouts, and the per-minute retry budget can defer a due try by minutes.
pub(super) const WATCHER_STALL_SECS: i64 = 15 * 60;

/// The result event whose throttled review the watcher will still retry on this job: turn 1 while its
/// price is reserved, or (once turn 1 is settled) the turn the watcher settles next, while it is
/// delivered and its price held, chosen exactly as the watcher's turn pass chooses it. `get_job`
/// leaves that throttle to the watcher instead of re-requesting it. `None` when the watcher will not
/// retry it (no reservation, a settled job, a different hold, every try used), and also `None` while
/// the watcher has not started or finished a settle pass for [`WATCHER_STALL_SECS`]: a watcher that
/// wedged or died then no longer keeps `get_job` from re-running the review.
pub(super) fn watcher_throttle_retry(context: &BuyerContext, job_id: &str) -> Option<String> {
    let last_pass = context
        .watcher_pass_unix
        .load(std::sync::atomic::Ordering::Relaxed);
    if super::now_unix().saturating_sub(last_pass) > WATCHER_STALL_SECS {
        return None;
    }
    let pending = |status: crate::review::state::Status| {
        throttle_retry_at(context, &status).map(|_| status.subject.event)
    };
    let reserved = matches!(
        context.store.reservation(job_id),
        Ok(Some((ReservationState::Reserved, _)))
    );
    if reserved {
        if let Some(retry) = auto_settle_review_hold(context, job_id)
            .ok()
            .flatten()
            .and_then(pending)
        {
            return Some(retry);
        }
    }
    if !context.home.config.sessions.enabled() || !session_reply::turn_one_settled(context, job_id)
    {
        return None;
    }
    let turns = context.store.session_turns(job_id).ok()?;
    let turn = session_reply::next_unsettled_turn(&turns)?;
    if turn.state != "delivered" || !session_reply::turn_funds_held(context, turn) {
        return None;
    }
    turn_review_hold(context, job_id, &turn.followup_id)
        .ok()
        .flatten()
        .and_then(pending)
}

/// The watcher's gate past a review hold: `Some(try)` when the hold is a reviewer throttle whose
/// next try is due now and fits the per-minute budget. Every other hold stays held.
pub(super) fn take_throttle_retry(
    context: &BuyerContext,
    status: &crate::review::state::Status,
) -> Option<u32> {
    if !throttled_hold(status) {
        return None;
    }
    context
        .throttle_retries
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take(
            &status.subject.event,
            status.updated_unix,
            now_unix().max(0) as u64,
        )
}

/// The note for a turn-1 delivery whose review did not pass. `collect` re-runs the review (accept
/// reviews a delivery that has no bind yet), so it retries a review that did not FINISH (`error`:
/// reviewer down, timed out, failed) but can never override one that refused the delivery.
fn review_note(state: &str, detail: &str) -> String {
    if state == "policy_refused" && detail.contains(crate::review::PARTIAL_GUIDANCE) {
        return crate::review::PARTIAL_GUIDANCE.into();
    }
    match state {
        "error" => format!(
            "The delivery review did not finish ({state}: the reviewer was unreachable, timed out \
             or failed; see error), and the daemon does not retry that on its own. Call collect to \
             retry the review and the settle now; it never pays twice. If it keeps failing, see the \
             maxplayer-debug-buying skill. {NOT_A_HUMAN_DECISION}"
        ),
        // #1122: a signed verdict refusal names its unsafe ppm, threshold and verdict event id.
        // Neither the daemon nor a plain collect overrides it; only the human's explicit,
        // verdict-bound decision does (collect accept_review_verdict=<verdict event id>).
        "policy_refused" => format!(
            "The delivery review refused this delivery ({state}; the error names the unsafe \
             probability, the local threshold and the verdict event id). The daemon never settles \
             a refused delivery, and a plain collect re-runs the same verdict, so it cannot \
             override a refusal; nothing is paid unless the review passes. This is the human's \
             decision: relay those numbers to them. Only if they accept this exact verdict, call \
             collect with accept_review_verdict set to the verdict event id; otherwise raise \
             review.reject_at_or_above_ppm or leave it unsettled. See the maxplayer-debug-buying \
             skill."
        ),
        _ => format!(
            "The delivery review refused this delivery ({state}; see error). collect re-runs the \
             review, so it cannot override a refusal; nothing is paid unless a review passes. See \
             the maxplayer-debug-buying skill."
        ),
    }
}

fn settled_turn_one(f: &Facts) -> Value {
    let mode = if f.awarded { MODE_AUTO } else { MODE_MANUAL };
    body(
        mode,
        "settled",
        1,
        f.results_path.as_deref(),
        None,
        "Settled: the delivery was accepted, verified, paid (a free job pays nothing) and \
         settled. An inline answer is written to results_path. A git delivery (delivery: \"store\") \
         is NOT written to disk: it stays in the buyer store. Read its files with read_delivery, or \
         extract it on purpose with `maxplayer delivery extract <job_id>` into a throwaway folder; \
         never start an agent session or run git inside an extracted folder before reviewing it. \
         commit_oid, files and pay here are what collect would return, so collect is not \
         needed: it is idempotent and would only repeat them, without paying again."
            .to_owned(),
    )
}

/// `seller_failure`: the seller's own reason (`code: text`) when it reported the failure.
fn released(seller_failure: Option<&str>) -> Value {
    let mut note = "Nothing to settle: this job's reservation was released (no payable delivery: a \
         seller failure report, a missed deadline, or an award that never completed). Nothing will \
         be paid, and there is nothing to collect."
        .to_owned();
    if let Some(why) = seller_failure {
        note.push_str(&format!(" The seller reported a failure: {why}."));
    }
    body(MODE_AUTO, "none", 1, None, None, note)
}

/// A session turn ≥ 2. The delivery watcher settles these too (`session_reply::settle_delivered_turns`,
/// strictly in turn order, same `settle_turn` path as `collect turn=<n>`), so the mode is `auto`
/// unless the turn's price is not held (then nothing the daemon holds can pay it: `manual`).
fn turn_hint(turn: &Turn) -> Value {
    let n = turn.turn;
    let retry = DELIVERY_RECHECK_INTERVAL.as_secs();
    match turn.state.as_str() {
        "collected" => body(
            MODE_AUTO,
            "settled",
            n,
            turn.results_path.as_deref(),
            None,
            format!(
                "Turn {n} is settled: accepted, verified and paid (a free job pays nothing). An \
                 inline answer is under results_path; a git delivery stays in the buyer store \
                 (read_delivery with turn={n}, or `maxplayer delivery extract <job_id> --turn {n}`). \
                 collect is not needed: it never pays twice."
            ),
        ),
        "delivered" if !turn.funds_held => body(
            MODE_MANUAL,
            "collect_required",
            n,
            None,
            turn.failure.as_deref(),
            format!(
                "Turn {n} was delivered, but the daemon holds no reservation for it, so its \
                 delivery watcher does not settle it. Call collect with turn={n} yourself. \
                 {NOT_A_HUMAN_DECISION}"
            ),
        ),
        "delivered" => {
            // The review hold first, as on turn 1 (a throttled settle also leaves a refusal).
            if let Some((state, detail)) = turn.review_hold.as_ref() {
                if state == "pending" {
                    return body(
                        MODE_AUTO,
                        "settling",
                        n,
                        None,
                        None,
                        format!(
                            "Turn {n} was delivered; its delivery review is in flight. The daemon \
                             settles it on its own once the review passes (within {retry}s). \
                             Re-check with get_job shortly. {NOT_A_HUMAN_DECISION}"
                        ),
                    );
                }
                if let Some(at) = turn.review_retry_at {
                    return body(
                        MODE_AUTO,
                        "settling",
                        n,
                        None,
                        Some(detail),
                        throttle_note(at, &format!(" with turn={n}")),
                    );
                }
                if matches!(state.as_str(), "policy_refused" | "input_refused") {
                    return review_failure(
                        n, state, detail,
                        format!("Turn {n} was refused. Retrying unchanged input cannot resolve it. Later turns have no verdict override; leave this delivery unsettled."),
                    );
                }
                return body(
                    MODE_AUTO,
                    "failed",
                    n,
                    None,
                    Some(detail),
                    format!(
                        "The delivery review of turn {n} did not pass ({state}; see error), and the \
                         daemon does not retry that on its own. Fix the cause, then call collect \
                         with turn={n} to retry explicitly; see the maxplayer-debug-buying skill."
                    ),
                );
            }
            if let Some(error) = turn.failure.as_deref() {
                if let Some(review) = recorded_review(n, error) {
                    return review;
                }
                return body(
                    MODE_AUTO,
                    "failed",
                    n,
                    None,
                    Some(error),
                    format!(
                        "The daemon's last attempt to settle turn {n} was refused (see error). It \
                         retries on each new relay event and at least every {retry}s. Call collect \
                         with turn={n} to retry now and read the full refusal; collect never pays \
                         twice. If it keeps failing, read the maxplayer-debug-buying skill."
                    ),
                );
            }
            body(
                MODE_AUTO,
                "settling",
                n,
                None,
                None,
                format!(
                    "Turn {n} was delivered. The buyer daemon is settling it on its own (accept, \
                     verify, pay this turn's reserved price; a git delivery stays in the buyer \
                     store), normally within seconds. Re-check with get_job \
                     shortly; collect is not needed. {NOT_A_HUMAN_DECISION}"
                ),
            )
        }
        "refused" | "no_response" => body(
            MODE_AUTO,
            "none",
            n,
            None,
            None,
            format!(
                "Turn {n} ended without a payable result ({}{}); its reservation was released and \
                 there is nothing to collect for it.",
                turn.state,
                turn.seller_failure
                    .as_deref()
                    .map(|why| format!(": the seller said {why}"))
                    .unwrap_or_default()
            ),
        ),
        _ => body(
            MODE_AUTO,
            "awaiting_delivery",
            n,
            None,
            None,
            format!(
                "Turn {n} is in flight; poll get_job wait_for=result. The daemon settles it on its \
                 own when it lands; collect is not needed."
            ),
        ),
    }
}

/// The review hold the delivery watcher skips a job on: a delivery review that is pending or did
/// not pass, for a job with no accept-bind yet, when buyer delivery review is enabled for its
/// seller. Shared by the watcher and [`facts`] so the hint can never disagree with what the watcher
/// actually does.
pub(super) fn auto_settle_review_hold(
    context: &BuyerContext,
    job_id: &str,
) -> Result<Option<crate::review::state::Status>, String> {
    let review_enabled = context
        .store
        .award_record(job_id)
        .ok()
        .flatten()
        .map(|award| {
            context
                .home
                .config
                .review
                .enabled(crate::kinds::JOB_RESULT_KIND, &award.seller_pubkey)
                .unwrap_or(true)
        })
        .unwrap_or(context.home.config.review.buyer_delivery);
    if !review_enabled
        || !matches!(
            job_lifecycle::load_accepted_bind(&context.home, job_id),
            Ok(None)
        )
    {
        return Ok(None);
    }
    crate::review::state::blocked_job(&context.home.root, job_id)
}

/// The review hold on session turn `followup_id` of `job_id`: the turn-≥ 2 twin of
/// [`auto_settle_review_hold`], shared by the watcher's turn pass and [`facts`].
///
/// Keying: a turn's buyer delivery review runs in `accept_turn_async` with subject `{offer: job_id,
/// event: <turn result id>}`, and `review::state::write` files every RESULT-kind status under the
/// OFFER (`review-job-status/<job_id>.json`), the same file turn 1 uses. So the hold is read off the
/// job's file, then attributed: a status whose subject is turn 1's or an already settled turn's
/// result is history, not this turn's hold. Any other blocking status is this turn's, because
/// `reply` refuses to start turn n + 1 while turn n is unsettled, so at most one turn is ever
/// delivered and unsettled per job. No hold once the turn's accept-bind exists (its review passed:
/// the pass is recorded before the bind is written), or when delivery review is off for the seller.
pub(super) fn turn_review_hold(
    context: &BuyerContext,
    job_id: &str,
    followup_id: &str,
) -> Result<Option<crate::review::state::Status>, String> {
    let review_enabled = context
        .store
        .award_record(job_id)
        .ok()
        .flatten()
        .map(|award| {
            context
                .home
                .config
                .review
                .enabled(crate::kinds::JOB_RESULT_KIND, &award.seller_pubkey)
                .unwrap_or(true)
        })
        .unwrap_or(context.home.config.review.buyer_delivery);
    if !review_enabled
        || !matches!(
            job_lifecycle::load_accepted_bind(&context.home, followup_id),
            Ok(None)
        )
    {
        return Ok(None);
    }
    let Some(status) = crate::review::state::blocked_job(&context.home.root, job_id)? else {
        return Ok(None);
    };
    let turn_one = job_lifecycle::load_accepted_bind(&context.home, job_id)
        .ok()
        .flatten()
        .map(|bind| bind.result_id);
    let settled = context
        .store
        .session_turns(job_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|t| t.state == "collected" && t.followup_id != followup_id)
        .filter_map(|t| t.result_id);
    let history = turn_one
        .into_iter()
        .chain(settled)
        .any(|result| result == status.subject.event);
    Ok((!history).then_some(status))
}

/// Record (`Some`) or clear (`None`) the last refused settle under `key` — the job id, or a turn's
/// follow-up id.
pub(super) fn note_refusal(context: &BuyerContext, key: &str, refusal: Option<String>) {
    let mut failures = context
        .settle_failures
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match refusal {
        Some(error) => {
            failures.insert(key.to_owned(), error);
        }
        None => {
            failures.remove(key);
        }
    }
}

/// A settle that stopped because the job's history could not be read (relay or local content store),
/// as [`note_refusal`] records it: the `Display` of `CollectError::Lifecycle(Relay(_))`.
fn relay_read_failed(error: &str) -> bool {
    error.starts_with("collect: job lifecycle relay: ")
}

/// A settle pass read the job's history and found nothing delivered. That answers an earlier failed
/// read, so drop its record; otherwise `get_job` shows it until the job settles. Any other refusal
/// stays: "nothing delivered" says nothing about it.
pub(super) fn note_nothing_delivered(context: &BuyerContext, key: &str) {
    // One lock for the check and the removal: a refusal recorded in between must survive.
    let mut failures = context
        .settle_failures
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if failures.get(key).is_some_and(|error| relay_read_failed(error)) {
        failures.remove(key);
    }
}

fn last_refusal(context: &BuyerContext, key: &str) -> Option<String> {
    context
        .settle_failures
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(key)
        .cloned()
}

fn existing_dir(home: &MaxplayerHome, name: &str) -> Option<String> {
    collect::results_dest(home, name, None)
        .ok()
        .filter(|path| path.is_dir())
        .map(|path| path.display().to_string())
}

/// Gather [`Facts`] for `job_id`. `Err` when the reservation ledger cannot be read: the hint is then
/// `null`, never a guess (an unreadable ledger is unknown, not "nothing reserved").
pub(super) fn facts(
    context: &BuyerContext,
    job_id: &str,
    awarded: bool,
    delivered: bool,
) -> Result<Facts, String> {
    let reservation = context
        .store
        .reservation(job_id)
        .map_err(|e| e.to_string())?
        .map(|(state, _)| state);
    let (review_hold, review_retry_at) = if awarded {
        match auto_settle_review_hold(context, job_id) {
            Ok(Some(status)) => {
                let at = throttle_retry_at(context, &status);
                (Some((status.state, status.detail)), at)
            }
            Ok(None) => (None, None),
            // The watcher skips a job whose hold it cannot read, so the hint reports it as held.
            Err(error) => (Some(("error".to_owned(), error)), None),
        }
    } else {
        (None, None)
    };
    let latest_turn = if context.home.config.sessions.enabled() {
        let turns = context
            .store
            .session_turns(job_id)
            .map_err(|e| e.to_string())?;
        // The turn the watcher settles next (as in `watcher_throttle_retry`), so a dead row of a
        // retried turn is never reported over the live retry; once none is left, the latest turn,
        // its live row first, so a settled or failed last turn still shows.
        session_reply::next_unsettled_turn(&turns)
            .or_else(|| {
                turns
                    .iter()
                    .max_by_key(|t| (t.turn, session_reply::live(t), t.deadline_unix))
            })
            .cloned()
            .map(|t| {
                let (review_hold, review_retry_at) = if t.state == "delivered" {
                    match turn_review_hold(context, job_id, &t.followup_id) {
                        Ok(Some(status)) => {
                            let at = throttle_retry_at(context, &status);
                            (Some((status.state, status.detail)), at)
                        }
                        Ok(None) => (None, None),
                        // The watcher skips a turn whose hold it cannot read: report it as held.
                        Err(error) => (Some(("error".to_owned(), error)), None),
                    }
                } else {
                    (None, None)
                };
                Turn {
                    turn: t.turn,
                    failure: last_refusal(context, &t.followup_id),
                    seller_failure: (t.state == "refused")
                        .then(|| {
                            super::seller_failure::stored(context, &t.followup_id, Some(&t.followup_id))
                        })
                        .flatten(),
                    results_path: existing_dir(
                        &context.home,
                        &crate::session::collect_dir_name(job_id, t.turn),
                    ),
                    funds_held: session_reply::turn_funds_held(context, &t),
                    review_hold,
                    review_retry_at,
                    state: t.state,
                }
            })
    } else {
        None
    };
    Ok(Facts {
        awarded,
        reservation,
        free_collected: collect::free_collect_record_path(&context.home, job_id).exists(),
        delivered,
        results_path: existing_dir(&context.home, job_id),
        failure: last_refusal(context, job_id),
        review_hold,
        review_retry_at,
        latest_turn,
        seller_failure: (reservation == Some(ReservationState::Released))
            .then(|| super::seller_failure::stored(context, job_id, None))
            .flatten(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1472 review (advisor-2 r1) M2: a released job's note names the seller's reported failure.
    #[test]
    fn a_released_job_names_the_sellers_failure() {
        let mut f = Facts {
            awarded: true,
            reservation: Some(ReservationState::Released),
            ..Default::default()
        };
        let plain = hint(&f)["note"].as_str().unwrap().to_owned();
        assert!(!plain.contains("The seller reported"), "{plain}");
        f.seller_failure = Some("delivery_failed: answer over the cap".into());
        let note = hint(&f)["note"].as_str().unwrap().to_owned();
        assert!(
            note.ends_with(" The seller reported a failure: delivery_failed: answer over the cap."),
            "{note}"
        );
        f.awarded = false;
        assert_eq!(hint(&f)["note"].as_str().unwrap(), note, "unawarded: the same");
    }

    fn reserved_award() -> Facts {
        Facts {
            awarded: true,
            reservation: Some(ReservationState::Reserved),
            ..Default::default()
        }
    }

    fn state(value: &Value) -> (&str, &str, u64) {
        (
            value["mode"].as_str().expect("mode"),
            value["state"].as_str().expect("state"),
            value["turn"].as_u64().expect("turn"),
        )
    }

    fn note(value: &Value) -> &str {
        value["note"].as_str().expect("note")
    }

    // The incident shape: awarded, reserved, delivered, nothing recorded. The response must say
    // the daemon is settling it, and must tell the agent not to put collect to the human.
    #[test]
    fn a_fresh_delivery_reads_settling_and_forbids_asking_the_human() {
        let hint = hint(&Facts {
            delivered: true,
            ..reserved_award()
        });
        assert_eq!(state(&hint), ("auto", "settling", 1));
        assert!(note(&hint).contains("settling this on its own"), "{hint}");
        assert!(
            note(&hint).contains("Do not ask the human whether to collect"),
            "{hint}"
        );
        assert!(
            note(&hint).contains("Re-check with get_job shortly"),
            "{hint}"
        );
        assert!(hint.get("results_path").is_none() && hint.get("error").is_none());
    }

    #[test]
    fn a_spent_reservation_reads_settled_with_the_results_path() {
        let hint = hint(&Facts {
            awarded: true,
            reservation: Some(ReservationState::Spent),
            delivered: true,
            results_path: Some("/h/results/j".into()),
            // A stale refusal from before the settle must not outrank the ledger.
            failure: Some("old".into()),
            ..Default::default()
        });
        assert_eq!(state(&hint), ("auto", "settled", 1));
        assert_eq!(hint["results_path"], json!("/h/results/j"));
        assert!(note(&hint).contains("collect is not needed"), "{hint}");
        assert!(note(&hint).contains("without paying again"), "{hint}");
        assert!(hint.get("error").is_none());
    }

    // A free job: the watcher flips its zero reservation to spent; the free record is the
    // independent evidence when no reservation row exists (an externally accepted free job).
    #[test]
    fn a_free_collect_record_reads_settled() {
        let hint = hint(&Facts {
            awarded: false,
            reservation: None,
            free_collected: true,
            results_path: Some("/h/results/j".into()),
            ..Default::default()
        });
        assert_eq!(state(&hint), ("manual", "settled", 1));
        assert_eq!(hint["results_path"], json!("/h/results/j"));
    }

    #[test]
    fn a_recorded_refusal_reads_failed_and_points_at_collect() {
        let hint = hint(&Facts {
            delivered: true,
            failure: Some("wallet holds no funds".into()),
            ..reserved_award()
        });
        assert_eq!(state(&hint), ("auto", "failed", 1));
        assert_eq!(hint["error"], json!("wallet holds no funds"));
        assert!(note(&hint).contains("Call collect to retry now"), "{hint}");
        assert!(note(&hint).contains("maxplayer-debug-buying"), "{hint}");
        assert!(note(&hint).contains("never pays twice"), "{hint}");
    }

    #[test]
    fn file_issues_survive_recorded_refusal_without_status_file() {
        use crate::review::{VERDICT_REFUSED_PREFIX, PARTIAL_GUIDANCE};
        let error = |paths: &str| format!(
            "collect: job lifecycle input: {VERDICT_REFUSED_PREFIX} partial Git review: {PARTIAL_GUIDANCE} Unscreened paths (untrusted): {paths}"
        );
        let refusal = error(r#"["media.zip"]"#);
        let held = hint(&Facts {
            delivered: true,
            failure: Some(refusal.clone()),
            ..reserved_award()
        });
        assert_eq!(held["error"], refusal);
        assert_eq!(held["file_issues"][0]["path"], "media.zip");
        assert_eq!(held["file_issues"][0]["override_available"], true);
        assert_eq!(recorded_review(2, &refusal).unwrap()["file_issues"][0]["override_available"], false);
        for invalid in ["[]", r#"["../file"]"#, r#"[ "x" ]"#] {
            assert!(recorded_review(1, &error(invalid)).unwrap().get("file_issues").is_none());
        }
        assert!(recorded_review(1, &format!("seller: {refusal}")).is_none());
    }

    #[test]
    fn file_issues_are_for_review_holds_only() {
        use crate::review::{FileIssue, FileReason, FileSide};
        let issue = FileIssue { path: "assets/broken.png".into(), side: FileSide::New, reason: FileReason::ImageUnreadable };
        let detail = issue.detail();
        let held = hint(&Facts {
            delivered: true,
            review_hold: Some(("input_refused".into(), detail.clone())),
            ..reserved_award()
        });
        assert_eq!(held["file_issues"][0]["path"], issue.path);
        assert_eq!(held["file_issues"][0]["reason"], "image_unreadable");
        assert_eq!(held["file_issues"][0]["override_available"], false);
        assert!(held["error"].as_str().unwrap().contains("Re-export"));
        assert!(body(MODE_AUTO, "failed", 1, None, Some(&detail), String::new()).get("file_issues").is_none());
    }

    #[test]
    fn a_review_hold_reads_failed_unless_the_review_is_still_pending() {
        let held = hint(&Facts {
            delivered: true,
            review_hold: Some(("error".into(), "review timed out".into())),
            ..reserved_award()
        });
        assert_eq!(state(&held), ("auto", "failed", 1));
        assert_eq!(held["error"], json!("review timed out"));
        assert!(
            note(&held).contains("does not retry that on its own"),
            "{held}"
        );
        assert!(
            note(&held).contains("Call collect to retry the review"),
            "{held}"
        );

        // A refusal is not retryable by collect: it re-runs the review, it does not override it.
        for refused in ["policy_refused", "input_refused"] {
            let hint = hint(&Facts {
                delivered: true,
                review_hold: Some((refused.into(), "threshold".into())),
                ..reserved_award()
            });
            assert_eq!(state(&hint), ("auto", "failed", 1));
            assert!(note(&hint).contains("cannot override a refusal"), "{hint}");
            assert!(!note(&hint).contains("Call collect to retry"), "{hint}");
            // #1122: only a verdict refusal offers the verdict-bound human decision.
            assert_eq!(
                note(&hint).contains("accept_review_verdict"),
                refused == "policy_refused",
                "{hint}"
            );
            assert!(!note(&hint).contains("Do not ask the human"), "{hint}");
        }

        let pending = hint(&Facts {
            delivered: true,
            review_hold: Some(("pending".into(), "Waiting".into())),
            ..reserved_award()
        });
        assert_eq!(state(&pending), ("auto", "settling", 1));
        assert!(note(&pending).contains("Do not ask the human"), "{pending}");
    }

    #[test]
    fn a_recorded_verdict_refusal_reads_failed_with_the_verdict_decision() {
        let refusal = format!(
            "collect: {} this delivery: unsafe probability 900000 ppm; verdict event {}",
            crate::review::VERDICT_REFUSED_PREFIX,
            "c".repeat(64)
        );
        let held = hint(&Facts {
            delivered: true,
            failure: Some(refusal.clone()),
            ..reserved_award()
        });
        assert_eq!(state(&held), ("auto", "failed", 1));
        assert_eq!(held["error"], json!(refusal));
        assert!(note(&held).contains("accept_review_verdict"), "{held}");
        assert!(!note(&held).contains("Call collect to retry now"), "{held}");
        // Any other recorded refusal keeps the generic retry note.
        let other = hint(&Facts {
            delivered: true,
            failure: Some("collect: review: timeout; retry available".into()),
            ..reserved_award()
        });
        assert!(
            note(&other).contains("Call collect to retry now"),
            "{other}"
        );
        assert!(!note(&other).contains("accept_review_verdict"), "{other}");
    }

    /// rpt_…EMPYE26W: one failed history read before the delivery read as a failed settle, so the
    /// buyer took a job still in work for a lost one.
    #[test]
    fn a_failed_read_before_the_delivery_is_not_a_failed_settle() {
        let error = SettleJobError::Pay(collect::CollectError::Lifecycle(
            job_lifecycle::JobLifecycleError::Relay("lifecycle history incomplete".into()),
        ))
        .to_string();
        let waiting = hint(&Facts {
            failure: Some(error.clone()),
            ..reserved_award()
        });
        assert_eq!(state(&waiting), ("auto", "awaiting_delivery", 1), "{waiting}");
        // The error can quote the relay: it goes in its own field, never into the instructions.
        assert_eq!(waiting["error"], json!(error), "{waiting}");
        assert!(!note(&waiting).contains(&error), "{waiting}");
        assert!(note(&waiting).contains("not a job failure"), "{waiting}");

        // Once delivered, the same error did stop a settle.
        let delivered = hint(&Facts {
            delivered: true,
            failure: Some(error),
            ..reserved_award()
        });
        assert_eq!(state(&delivered), ("auto", "failed", 1), "{delivered}");
        // Any other refusal reads failed whatever the view shows.
        let refused = hint(&Facts {
            failure: Some("collect: wallet holds no funds".into()),
            ..reserved_award()
        });
        assert_eq!(state(&refused), ("auto", "failed", 1), "{refused}");
    }

    #[test]
    fn nothing_to_settle_reads_none_or_awaiting_delivery() {
        assert_eq!(state(&hint(&Facts::default())), ("auto", "none", 1));
        let released = hint(&Facts {
            awarded: true,
            reservation: Some(ReservationState::Released),
            delivered: true,
            ..Default::default()
        });
        assert_eq!(state(&released), ("auto", "none", 1));
        assert!(note(&released).contains("nothing to collect"), "{released}");
        assert_eq!(
            state(&hint(&reserved_award())),
            ("auto", "awaiting_delivery", 1)
        );
    }

    // Outside the watcher's work set (awards JOIN reservations): an award with no reservation row.
    #[test]
    fn an_award_without_a_reservation_is_manual() {
        let awarded = Facts {
            awarded: true,
            ..Default::default()
        };
        assert_eq!(state(&hint(&awarded)), ("manual", "awaiting_delivery", 1));
        let delivered = hint(&Facts {
            delivered: true,
            ..awarded
        });
        assert_eq!(state(&delivered), ("manual", "collect_required", 1));
    }

    // Turns ≥ 2 are auto-settled by the delivery watcher, exactly like turn 1: the hint says so,
    // still forbids asking the human, and falls back to manual only when no price is held.
    #[test]
    fn session_turns_two_and_later_are_auto() {
        let base = Facts {
            awarded: true,
            reservation: Some(ReservationState::Spent),
            ..Default::default()
        };
        let with = |turn: Turn| {
            hint(&Facts {
                latest_turn: Some(Turn { turn: 2, ..turn }),
                ..base.clone()
            })
        };
        let held = |state: &str| Turn {
            state: state.into(),
            funds_held: true,
            ..Default::default()
        };
        let due = with(held("delivered"));
        assert_eq!(state(&due), ("auto", "settling", 2));
        assert!(note(&due).contains("settling it on its own"), "{due}");
        assert!(note(&due).contains("collect is not needed"), "{due}");
        assert!(note(&due).contains("Do not ask the human"), "{due}");
        assert!(!note(&due).contains("does NOT settle"), "{due}");

        let refused = with(Turn {
            failure: Some("integrity".into()),
            ..held("delivered")
        });
        assert_eq!(state(&refused), ("auto", "failed", 2));
        assert_eq!(refused["error"], json!("integrity"));
        assert!(note(&refused).contains("collect with turn=2"), "{refused}");

        let review_failed = with(Turn {
            review_hold: Some(("error".into(), "review timed out".into())),
            ..held("delivered")
        });
        assert_eq!(state(&review_failed), ("auto", "failed", 2));
        assert_eq!(review_failed["error"], json!("review timed out"));
        assert!(
            note(&review_failed).contains("does not retry that on its own"),
            "{review_failed}"
        );
        let review_pending = with(Turn {
            review_hold: Some(("pending".into(), "Waiting".into())),
            ..held("delivered")
        });
        assert_eq!(state(&review_pending), ("auto", "settling", 2));

        let done = with(Turn {
            results_path: Some("/h/results/j-t2".into()),
            ..held("collected")
        });
        assert_eq!(state(&done), ("auto", "settled", 2));
        assert_eq!(done["results_path"], json!("/h/results/j-t2"));

        assert_eq!(state(&with(held("sent"))), ("auto", "awaiting_delivery", 2));
        assert_eq!(
            state(&with(Turn {
                state: "no_response".into(),
                ..Default::default()
            })),
            ("auto", "none", 2)
        );

        // No price held (outside the watcher's work set): collect is required, still not a human
        // decision.
        let unheld = with(Turn {
            state: "delivered".into(),
            ..Default::default()
        });
        assert_eq!(state(&unheld), ("manual", "collect_required", 2));
        assert!(note(&unheld).contains("collect with turn=2"), "{unheld}");
        assert!(note(&unheld).contains("Do not ask the human"), "{unheld}");
    }

    // ★ The watcher's own throttle retries: the first wait outlasts the reviewer's 60 s window,
    // each throttled try waits longer (from its own status time), the last entry ends them, and at
    // most THROTTLE_RETRIES_PER_MINUTE start in any minute across all held reviews.
    #[test]
    fn throttle_retries_back_off_end_after_the_last_try_and_share_a_minute_budget() {
        let t0 = 1_700_000_000;
        let mut retries = ThrottleRetries::default();
        assert_eq!(retries.due_at("a", t0), Some(t0 + 65));
        assert_eq!(
            retries.take("a", t0, t0 + 64),
            None,
            "not before the first wait"
        );
        assert_eq!(retries.take("a", t0, t0 + 65), Some(1));
        let mut updated = t0 + 70;
        for (n, delay) in THROTTLE_RETRY_DELAYS_SECS.iter().enumerate().skip(1) {
            assert_eq!(retries.due_at("a", updated), Some(updated + delay));
            assert_eq!(
                retries.take("a", updated, updated + delay - 1),
                None,
                "try {n}"
            );
            assert_eq!(
                retries.take("a", updated, updated + delay),
                Some(n as u32 + 1)
            );
            updated += delay + 5;
        }
        assert_eq!(retries.due_at("a", updated), None, "every try used");
        assert_eq!(retries.take("a", updated, updated + 100_000), None);
        assert_eq!(
            retries.due_at("b", updated),
            Some(updated + 65),
            "per held review"
        );

        let mut retries = ThrottleRetries::default();
        let now = t0 + 1_000;
        for n in 0..THROTTLE_RETRIES_PER_MINUTE {
            assert_eq!(retries.take(&format!("job{n}"), t0, now), Some(1));
        }
        assert_eq!(
            retries.take("late", t0, now + 59),
            None,
            "this minute's budget is used"
        );
        assert_eq!(
            retries.due_at("late", t0),
            Some(t0 + 65),
            "a refused take is not a try"
        );
        assert_eq!(
            retries.take("late", t0, now + 60),
            Some(1),
            "the next minute has room"
        );
    }

    // ★ A throttled delivery review that the watcher will retry reads `settling` (so neither the
    // agent nor `reply` is sent to collect), keeps the error, and warns that collect loops count
    // against the same limit. Once the tries are used up it reads `failed` like any review error.
    #[test]
    fn a_throttled_review_hold_reads_settling_while_the_watcher_will_retry_it() {
        let detail =
            "review: reviewer error (rate_limited); next step blocked; explicit retry available";
        let hold = Some(("error".to_owned(), detail.to_owned()));
        let retrying = hint(&Facts {
            delivered: true,
            review_hold: hold.clone(),
            review_retry_at: Some(1_700_000_065),
            ..reserved_award()
        });
        assert_eq!(state(&retrying), ("auto", "settling", 1));
        assert_eq!(retrying["error"], json!(detail));
        assert!(
            note(&retrying).contains("retries it on its own, not before unix time 1700000065"),
            "{retrying}"
        );
        assert!(
            note(&retrying).contains("do not repeat it in a loop"),
            "{retrying}"
        );
        assert!(
            note(&retrying).contains("Do not ask the human"),
            "{retrying}"
        );
        assert!(!note(&retrying).contains("does not retry"), "{retrying}");

        let exhausted = hint(&Facts {
            delivered: true,
            review_hold: hold.clone(),
            review_retry_at: None,
            ..reserved_award()
        });
        assert_eq!(state(&exhausted), ("auto", "failed", 1));
        assert!(
            note(&exhausted).contains("Call collect to retry the review"),
            "{exhausted}"
        );

        let turn = |review_retry_at| {
            hint(&Facts {
                awarded: true,
                reservation: Some(ReservationState::Spent),
                latest_turn: Some(Turn {
                    turn: 2,
                    state: "delivered".into(),
                    funds_held: true,
                    review_hold: hold.clone(),
                    review_retry_at,
                    ..Default::default()
                }),
                ..Default::default()
            })
        };
        let retrying = turn(Some(1_700_000_065));
        assert_eq!(state(&retrying), ("auto", "settling", 2));
        assert_eq!(retrying["error"], json!(detail));
        assert!(
            note(&retrying).contains("A collect with turn=2 retries at once"),
            "{retrying}"
        );
        assert_eq!(state(&turn(None)), ("auto", "failed", 2));
    }

    // ★ advisor r1 #4: the per-minute budget is a sliding window. One retry at t=100 and four at
    // t=159 leave room for exactly one more at t=160 (the t=100 start has aged out), not five.
    #[test]
    fn the_throttle_retry_budget_is_a_sliding_minute() {
        let mut retries = ThrottleRetries::default();
        assert_eq!(retries.take("j0", 0, 100), Some(1));
        for n in 1..THROTTLE_RETRIES_PER_MINUTE {
            assert_eq!(retries.take(&format!("j{n}"), 0, 159), Some(1));
        }
        assert_eq!(
            retries.take("k0", 0, 159),
            None,
            "five started in the last 60 s"
        );
        assert_eq!(
            retries.take("k0", 0, 160),
            Some(1),
            "the t=100 start aged out"
        );
        assert_eq!(
            retries.take("k1", 0, 160),
            None,
            "only one slot freed at the boundary"
        );
        assert_eq!(retries.take("k1", 0, 218), None);
        assert_eq!(
            retries.take("k1", 0, 219),
            Some(1),
            "the t=159 starts aged out"
        );

        // A clock stepped back does not leave the budget blocked until it catches up.
        let mut retries = ThrottleRetries::default();
        for n in 0..THROTTLE_RETRIES_PER_MINUTE {
            assert_eq!(retries.take(&format!("j{n}"), 0, 10_000), Some(1));
        }
        assert_eq!(retries.take("late", 0, 9_000), Some(1));
    }

    // advisor r1 #5: under the money lock the watcher settles only past the hold it read.
    #[test]
    fn the_watcher_settles_only_past_the_hold_it_read() {
        let status = |state: &str, updated_unix| crate::review::state::Status {
            subject: crate::review::Subject {
                offer: "c".repeat(64),
                event: "a".repeat(64),
                kind: crate::kinds::JOB_RESULT_KIND,
                commit: None,
            },
            state: state.into(),
            detail: "rate_limited".into(),
            retry: String::new(),
            updated_unix,
        };
        let seen = HoldSeen::of(&status("error", 100));
        assert!(hold_unchanged(Ok(None), None));
        assert!(
            hold_unchanged(Ok(None), Some(&seen)),
            "a collect passed the review"
        );
        assert!(hold_unchanged(Ok(Some(status("error", 100))), Some(&seen)));
        assert!(
            !hold_unchanged(Ok(Some(status("error", 101))), Some(&seen)),
            "re-run meanwhile"
        );
        assert!(!hold_unchanged(
            Ok(Some(status("pending", 100))),
            Some(&seen)
        ));
        assert!(
            !hold_unchanged(Ok(Some(status("error", 100))), None),
            "a hold appeared"
        );
        assert!(!hold_unchanged(Err("unreadable".into()), Some(&seen)));
        let mut timeout = status("error", 100);
        timeout.detail = "review: timeout".into();
        assert!(
            !hold_unchanged(Ok(Some(timeout)), Some(&seen)),
            "the same second, another error"
        );
    }

    // ★ advisor r1 #3: a try that fails before it reaches the reviewer leaves the status file's
    // updated_unix as it was; the next try still waits its full delay from the try's own start.
    #[test]
    fn a_try_that_never_reached_the_reviewer_still_backs_off() {
        let t0 = 1_700_000_000;
        let mut retries = ThrottleRetries::default();
        assert!(!retries.would_take("a", t0, t0 + 64));
        assert!(retries.would_take("a", t0, t0 + 65));
        assert_eq!(retries.tries("a"), 0, "looking takes nothing");
        // Deferred by the minute budget: try 1 starts at t0 + 125, not t0 + 65.
        assert_eq!(retries.take("a", t0, t0 + 125), Some(1));
        assert_eq!(retries.due_at("a", t0), Some(t0 + 125 + 120));
        assert_eq!(retries.take("a", t0, t0 + 126), None, "no 0 s backoff");
        assert_eq!(retries.take("a", t0, t0 + 244), None);
        assert_eq!(retries.take("a", t0, t0 + 245), Some(2));
        // A try that did reach the reviewer rewrote updated_unix later than its start.
        assert_eq!(retries.due_at("a", t0 + 300), Some(t0 + 300 + 240));
        // The last two delays are equal: try 6 still waits 600 s after try 5.
        let mut retries = ThrottleRetries::default();
        let mut now = t0;
        for (n, delay) in THROTTLE_RETRY_DELAYS_SECS.iter().enumerate() {
            now += delay;
            assert_eq!(retries.take("b", t0, now - 1), None, "try {}", n + 1);
            assert_eq!(retries.take("b", t0, now), Some(n as u32 + 1));
        }
        assert_eq!(retries.due_at("b", t0), None);
    }

    // ★ advisor r1 #1: a live throttle also leaves a settle refusal (the watcher's own settle
    // attempt failed with the throttle). The review hold decides the state, so the job still reads
    // `settling` while the watcher will retry, and the review-error note once it will not.
    #[test]
    fn a_review_hold_outranks_the_settle_refusal_it_caused() {
        let detail =
            "review: reviewer error (rate_limited); next step blocked; explicit retry available";
        let hold = Some(("error".to_owned(), detail.to_owned()));
        let failure = Some(format!("accept: {detail}"));
        let job = |review_retry_at| {
            hint(&Facts {
                delivered: true,
                failure: failure.clone(),
                review_hold: hold.clone(),
                review_retry_at,
                ..reserved_award()
            })
        };
        let retrying = job(Some(1_700_000_065));
        assert_eq!(state(&retrying), ("auto", "settling", 1));
        assert_eq!(retrying["error"], json!(detail));
        assert!(
            note(&retrying).contains("not before unix time 1700000065"),
            "{retrying}"
        );
        let exhausted = job(None);
        assert_eq!(state(&exhausted), ("auto", "failed", 1));
        assert!(
            note(&exhausted).contains("does not retry that on its own"),
            "{exhausted}"
        );
        assert!(!note(&exhausted).contains("at least every"), "{exhausted}");
        // A refusal with no review hold (the review passed; the pay step refused) is unchanged.
        let unpaid = hint(&Facts {
            delivered: true,
            failure: Some("no funds at an accepted mint".into()),
            ..reserved_award()
        });
        assert_eq!(state(&unpaid), ("auto", "failed", 1));
        assert!(note(&unpaid).contains("at least every"), "{unpaid}");

        let turn = |review_hold: Option<(String, String)>, review_retry_at| {
            hint(&Facts {
                awarded: true,
                reservation: Some(ReservationState::Spent),
                latest_turn: Some(Turn {
                    turn: 2,
                    state: "delivered".into(),
                    funds_held: true,
                    failure: failure.clone(),
                    review_hold,
                    review_retry_at,
                    ..Default::default()
                }),
                ..Default::default()
            })
        };
        let partial = turn(Some(("policy_refused".into(), crate::review::PARTIAL_GUIDANCE.into())), None);
        assert!(note(&partial).contains("no verdict override"));
        assert!(!note(&partial).contains("call collect"));
        let retrying = turn(hold.clone(), Some(1_700_000_065));
        assert_eq!(state(&retrying), ("auto", "settling", 2));
        assert!(
            note(&retrying).contains("A collect with turn=2 retries at once"),
            "{retrying}"
        );
        let exhausted = turn(hold.clone(), None);
        assert_eq!(state(&exhausted), ("auto", "failed", 2));
        assert!(
            note(&exhausted).contains("does not retry that on its own"),
            "{exhausted}"
        );
        let unpaid = turn(None, None);
        assert_eq!(state(&unpaid), ("auto", "failed", 2));
        assert!(note(&unpaid).contains("at least every"), "{unpaid}");
    }
}
