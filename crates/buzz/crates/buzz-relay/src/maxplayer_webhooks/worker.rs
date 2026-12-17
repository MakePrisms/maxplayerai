//! MAXPLAYER: the webhook delivery worker.
//!
//! Claims due outbox rows per community (leased, `SKIP LOCKED`, as the NIP-PL push worker
//! does), POSTs a claimed batch's signed pings concurrently and records each outcome:
//! retries after 5 s, 30 s, 2 min and 10 min on transport errors, 429 and 5xx (a longer
//! `Retry-After` wins, up to an hour), no retry on other answers, at most 30 deliveries per
//! agent per minute (the rest wait for the window), and the 20-failed-deliveries-over-24-
//! hours breaker in the store.
//!
//! A `claude-routine` delivery fires a Claude Code task's API trigger instead
//! ([`super::routine`]); every accepted fire starts a new session, so it is retried only
//! when none can have started ([`classify_routine`]). Its fires are counted against the
//! task's hourly cap first ([`deliver_routine`]): at the cap, and after a `429`, the ping is
//! postponed, not failed, and keeps coalescing until one fire goes out.
//!
//! One worker per relay process. The per-webhook rate limit (and the `webhook test`
//! throttle in `api`) are kept in memory, so they hold per process: the production relay
//! runs one process. Claims are leased, so a second worker never sends a row twice
//! while its lease holds; the lease outlasts a whole batch.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use buzz_core::CommunityId;
use buzz_db::maxplayer_webhooks::{ClaimedDelivery, DeliveryOutcome, FireSlot};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use tracing::{info, warn};

use buzz_db::maxplayer_webhooks::PRESET_CLAUDE_ROUTINE;

use super::send::{self, Auth, SendResult};
use super::{open_secret, routine, signing};
use crate::state::AppState;

/// Delay before retry n (1-based); after the last one a failure is final.
pub const RETRY_DELAYS_SECS: [i64; 4] = [5, 30, 120, 600];
/// A `Retry-After` longer than this is capped.
const MAX_RETRY_AFTER_SECS: u64 = 3600;
/// Deliveries per agent per [`RATE_WINDOW`].
pub const RATE_LIMIT: usize = 30;
const RATE_WINDOW: Duration = Duration::from_secs(60);
/// A claimed row is leased for this long. A batch is sent concurrently and each send is
/// capped at [`send::TIMEOUT`] in total, so this leaves a wide margin.
const CLAIM_SECS: i64 = 60;
const CLAIM_BATCH: i64 = 16;
/// Sends in flight at once across all agents; claiming waits when this many are open.
const MAX_IN_FLIGHT: usize = 64;
const IDLE_FLOOR: Duration = Duration::from_millis(250);
const IDLE_CEILING: Duration = Duration::from_secs(2);
const PRUNE_EVERY: Duration = Duration::from_secs(600);

/// Decide what a send's result means for a delivery on its `attempt`-th try.
pub fn classify(attempt: i32, result: &SendResult, now: DateTime<Utc>) -> DeliveryOutcome {
    if let Some(status) = result.status {
        if (200..300).contains(&status) {
            return DeliveryOutcome::Delivered {
                status: i32::from(status),
            };
        }
    }
    let status = result.status.map(i32::from);
    let error = match (result.status, &result.error) {
        (Some(s), _) => format!("HTTP {s}"),
        (None, Some(e)) => e.clone(),
        (None, None) => "request failed".to_owned(),
    };
    // A refused address or an invalid URL will not get better by retrying soon.
    let refused = result.status.is_none()
        && result
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with("refused") || e.starts_with("url"));
    let retryable = !refused
        && match result.status {
            None => true,
            Some(s) => s == 429 || (500..600).contains(&s),
        };
    let retry = usize::try_from(attempt).ok().and_then(|a| a.checked_sub(1));
    match (retryable, retry.and_then(|i| RETRY_DELAYS_SECS.get(i))) {
        (true, Some(&delay)) => {
            let hinted = result
                .retry_after
                .map(|s| s.min(MAX_RETRY_AFTER_SECS) as i64)
                .unwrap_or(0);
            DeliveryOutcome::Retry {
                status,
                error,
                at: now + TimeDelta::seconds(delay.max(hinted)),
            }
        }
        _ => DeliveryOutcome::Failed { status, error },
    }
}

/// A time as `show` prints it in a deferral note.
fn label(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Postpone a `claude-routine` ping to `at`, unless that is more than
/// [`routine::MAX_DEFER_SECS`] after it was queued: then it is given up, one failed delivery.
pub fn postpone_or_give_up(
    queued_at: DateTime<Utc>,
    at: DateTime<Utc>,
    status: Option<i32>,
    note: Option<String>,
) -> DeliveryOutcome {
    if at - queued_at > TimeDelta::seconds(routine::MAX_DEFER_SECS) {
        let why = note.unwrap_or_else(|| "deferred".to_owned());
        return DeliveryOutcome::Failed {
            status,
            error: format!(
                "gave up {} h after it was queued, still rate limited ({why})",
                routine::MAX_DEFER_SECS / 3600
            ),
        };
    }
    DeliveryOutcome::Postponed { at, status, note }
}

/// [`classify`] for a `claude-routine` fire. A retried fire that had reached Anthropic could
/// start a second session (the endpoint has no idempotency key), so only two failures are
/// retried. `429` (the hourly fire limit; no session started) is postponed rather than
/// retried: it waits `Retry-After` (5 s to 1 h; 5 min without one), however often, until the
/// ping is [`routine::MAX_DEFER_SECS`] old, and it never counts toward the breaker. A
/// request that surely was not sent (DNS failure, refused connection, deadline passing
/// before the request went out) follows the generic retry schedule. A timeout or broken
/// connection after sending, `5xx` and every other answer fail at once. A refused address
/// or an invalid URL is not retried, as for `generic`.
pub fn classify_routine(
    attempt: i32,
    result: &SendResult,
    now: DateTime<Utc>,
    queued_at: DateTime<Utc>,
) -> DeliveryOutcome {
    if result.status == Some(429) {
        let wait = result
            .retry_after
            .map(|s| {
                i64::try_from(s)
                    .unwrap_or(i64::MAX)
                    .clamp(routine::MIN_RETRY_AFTER_SECS, routine::MAX_RETRY_AFTER_SECS)
            })
            .unwrap_or(routine::RATE_LIMITED_BACKOFF_SECS);
        let at = now + TimeDelta::seconds(wait);
        return postpone_or_give_up(
            queued_at,
            at,
            Some(429),
            Some(format!(
                "deferred: HTTP 429 from Anthropic (rate limited) until {}",
                label(at)
            )),
        );
    }
    let generic = classify(attempt, result, now);
    let safe_to_retry = match result.status {
        Some(status) => status == 429,
        None => result.not_sent,
    };
    match generic {
        DeliveryOutcome::Retry { status, error, .. } if !safe_to_retry => {
            DeliveryOutcome::Failed { status, error }
        }
        other => other,
    }
}

/// Sliding one-minute window per (community, agent, webhook name): one agent's webhooks do
/// not share a budget.
#[derive(Default)]
pub struct RateLimiter {
    sent: HashMap<(CommunityId, Vec<u8>, String), VecDeque<Instant>>,
}

impl RateLimiter {
    /// Count a delivery if the webhook is under the limit. Otherwise return how long until
    /// the oldest send in the window leaves it, when the next one is allowed.
    pub fn admit(
        &mut self,
        community: CommunityId,
        pubkey: &[u8],
        name: &str,
        now: Instant,
    ) -> Result<(), Duration> {
        let window = self
            .sent
            .entry((community, pubkey.to_vec(), name.to_owned()))
            .or_default();
        while window
            .front()
            .is_some_and(|t| now.duration_since(*t) >= RATE_WINDOW)
        {
            window.pop_front();
        }
        if window.len() >= RATE_LIMIT {
            let oldest = window.front().copied().unwrap_or(now);
            return Err(RATE_WINDOW.saturating_sub(now.duration_since(oldest)));
        }
        window.push_back(now);
        Ok(())
    }

    fn forget_idle(&mut self, now: Instant) {
        self.sent.retain(|_, w| {
            w.back()
                .is_some_and(|t| now.duration_since(*t) < RATE_WINDOW)
        });
    }
}

/// The secrets a delivery is signed with: the current one, then the previous one while
/// its rotation grace lasts.
/// The registration's extra request header with its value opened, if it has one. A value
/// that does not open, or a header that fails the rules for the registration's preset,
/// reads as unreadable: the delivery then fails at once (no retry could fix it) and is never
/// sent without the header. A name without a value cannot be stored.
pub(crate) fn custom_header(
    keys: &nostr::Keys,
    delivery: &ClaimedDelivery,
) -> Result<Option<(String, String)>, String> {
    match (&delivery.header_name, &delivery.header_value_enc) {
        (None, None) => Ok(None),
        (Some(name), Some(sealed)) => {
            let value = open_secret(keys, sealed)?;
            super::custom_header::validate_name(name, &delivery.preset)?;
            super::custom_header::validate_value(&value).map_err(str::to_owned)?;
            Ok(Some((name.clone(), value)))
        }
        _ => Err("incomplete stored header".to_owned()),
    }
}

pub(crate) fn signing_secrets(
    keys: &nostr::Keys,
    delivery: &ClaimedDelivery,
    now: DateTime<Utc>,
) -> Result<Vec<String>, String> {
    let mut secrets = vec![open_secret(keys, &delivery.secret_enc)?];
    if let (Some(prev), Some(until)) = (&delivery.prev_secret_enc, delivery.prev_secret_until) {
        if until > now {
            secrets.push(open_secret(keys, prev)?);
        }
    }
    Ok(secrets)
}

/// Run until the process exits. Does nothing unless `MAXPLAYER_WEBHOOKS` is on.
pub async fn run(state: Arc<AppState>) {
    if !state.config.maxplayer_webhooks {
        return;
    }
    info!("maxplayer webhook delivery worker started");
    let mut limiter = RateLimiter::default();
    let in_flight = Arc::new(tokio::sync::Semaphore::new(MAX_IN_FLIGHT));
    // The first prune runs soon after start, so nothing waits on process uptime.
    let mut last_prune: Option<Instant> = None;
    let mut idle = IDLE_FLOOR;
    loop {
        let mut sent = false;
        let mut after = None;
        loop {
            let communities = match state.db.maxplayer_due_webhook_communities(after).await {
                Ok(c) if c.is_empty() => break,
                Ok(c) => c,
                Err(e) => {
                    warn!("webhook worker discovery failed: {e}");
                    break;
                }
            };
            after = communities.last().copied();
            for community in communities {
                let until = Utc::now() + TimeDelta::seconds(CLAIM_SECS);
                match state
                    .db
                    .maxplayer_claim_webhook_deliveries(
                        community,
                        CLAIM_BATCH,
                        until,
                        super::admission(&state.config),
                    )
                    .await
                {
                    Ok(batch) => {
                        sent |= deliver_batch(&state, &mut limiter, &in_flight, batch).await
                    }
                    Err(e) => warn!(%community, "webhook claim failed: {e}"),
                }
            }
        }
        if last_prune.is_none_or(|t| t.elapsed() >= PRUNE_EVERY) {
            let now = Instant::now();
            last_prune = Some(now);
            limiter.forget_idle(now);
            prune(&state).await;
        }
        // Deferred rows alone (an agent at its rate limit) do not keep the loop hot:
        // they are due again only when the window frees up.
        if sent {
            idle = IDLE_FLOOR;
        } else {
            tokio::time::sleep(idle).await;
            idle = (idle * 2).min(IDLE_CEILING);
        }
    }
}

/// Prune old delivered and failed rows of every active community that has any, found
/// from the table itself, in batches.
async fn prune(state: &AppState) {
    let mut after = None;
    loop {
        let communities = match state.db.maxplayer_prunable_webhook_communities(after).await {
            Ok(c) if c.is_empty() => return,
            Ok(c) => c,
            Err(e) => {
                warn!("webhook outbox prune discovery failed: {e}");
                return;
            }
        };
        after = communities.last().copied();
        for community in communities {
            loop {
                match state.db.maxplayer_prune_webhook_outbox(community).await {
                    Ok(n) if n >= buzz_db::maxplayer_webhooks::PRUNE_BATCH as u64 => continue,
                    Ok(_) => break,
                    Err(e) => {
                        warn!(%community, "webhook outbox prune failed: {e}");
                        break;
                    }
                }
            }
        }
    }
}

/// Start a claimed batch. Rate-limit admission is decided here, in order; each admitted
/// send then runs on its own task (at most [`MAX_IN_FLIGHT`] at once), so a receiver that
/// never answers holds up neither the rest of its batch nor the next claims, and every
/// send ends well inside its lease. Returns whether anything was sent.
async fn deliver_batch(
    state: &Arc<AppState>,
    limiter: &mut RateLimiter,
    in_flight: &Arc<tokio::sync::Semaphore>,
    batch: Vec<ClaimedDelivery>,
) -> bool {
    let mut sent = false;
    for delivery in batch {
        match limiter.admit(
            delivery.community,
            &delivery.pubkey,
            &delivery.name,
            Instant::now(),
        ) {
            Ok(()) => {
                sent = true;
                let Ok(permit) = Arc::clone(in_flight).acquire_owned().await else {
                    return sent;
                };
                let state = Arc::clone(state);
                tokio::spawn(async move {
                    deliver(&state, delivery).await;
                    drop(permit);
                });
            }
            Err(wait) => {
                let at = Utc::now()
                    + TimeDelta::from_std(wait).unwrap_or(TimeDelta::seconds(60))
                    + TimeDelta::milliseconds(50);
                // A routine ping keeps coalescing while it waits.
                let outcome = if delivery.preset == PRESET_CLAUDE_ROUTINE {
                    DeliveryOutcome::Postponed {
                        at,
                        status: None,
                        note: None,
                    }
                } else {
                    DeliveryOutcome::Deferred { at }
                };
                finish(state, &delivery, outcome).await;
            }
        }
    }
    sent
}

async fn deliver(state: &AppState, delivery: ClaimedDelivery) {
    let now = Utc::now();
    // A row whose lease ran out may already be claimed again; leave it to that claim.
    if now + TimeDelta::from_std(send::TIMEOUT).unwrap_or_default() >= delivery.lease_until {
        return;
    }
    let allow_http = state.config.maxplayer_webhooks_allow_http_loopback;
    if delivery.preset == PRESET_CLAUDE_ROUTINE {
        if let Some(outcome) = deliver_routine(state, &delivery, allow_http).await {
            finish(state, &delivery, outcome).await;
        }
        return;
    }
    let outcome = match (
        signing_secrets(&state.relay_keypair, &delivery, now),
        custom_header(&state.relay_keypair, &delivery),
    ) {
        (Err(_), _) => DeliveryOutcome::Failed {
            status: None,
            error: "stored secret is unreadable; set the webhook again".to_owned(),
        },
        (_, Err(_)) => DeliveryOutcome::Failed {
            status: None,
            error: "stored header is unreadable; set the webhook again".to_owned(),
        },
        (Ok(secrets), Ok(extra)) => {
            let body = serde_json::to_vec(&delivery.payload).unwrap_or_default();
            let refs: Vec<&[u8]> = secrets.iter().map(|s| s.as_bytes()).collect();
            let signature = signing::signature_header(now.timestamp(), &body, &refs);
            let auth = Auth::Signature {
                signature: &signature,
                header: extra.as_ref().map(|(n, v)| (n.as_str(), v.as_str())),
            };
            let result = send::post(&delivery.url, body, auth, allow_http).await;
            classify(delivery.attempt, &result, Utc::now())
        }
    };
    finish(state, &delivery, outcome).await;
}

/// One `claude-routine` fire. The fire is counted against the task's rolling cap first
/// (atomically, so concurrent sends cannot overrun it); at the cap, or while an earlier
/// postponement holds, nothing is sent and the ping is postponed to the next slot. A fire
/// that started no session gives its slot back. `None` when the count could not be read
/// or written: the row is left to its lease and claimed again.
async fn deliver_routine(
    state: &AppState,
    delivery: &ClaimedDelivery,
    allow_http: bool,
) -> Option<DeliveryOutcome> {
    let token = delivery
        .token_enc
        .as_deref()
        .ok_or_else(|| "no token".to_owned())
        .and_then(|sealed| open_secret(&state.relay_keypair, sealed));
    let Ok(token) = token else {
        return Some(DeliveryOutcome::Failed {
            status: None,
            error: "stored token is unreadable; set the webhook again".to_owned(),
        });
    };
    // Opened before a fire is counted, so an unreadable header never costs a slot.
    let Ok(extra) = custom_header(&state.relay_keypair, delivery) else {
        return Some(DeliveryOutcome::Failed {
            status: None,
            error: "stored header is unreadable; set the webhook again".to_owned(),
        });
    };
    let (cap, window) = routine::fire_cap(&state.config);
    let slot = state
        .db
        .maxplayer_reserve_routine_fire(
            delivery.community,
            &delivery.pubkey,
            &delivery.name,
            Utc::now(),
            cap,
            window,
            true,
        )
        .await;
    let reserved = match slot {
        Ok(FireSlot::Reserved(at)) => at,
        Ok(FireSlot::Full(at)) => {
            info!(community = %delivery.community, until = %label(at), "routine fire deferred at the fire cap");
            return Some(postpone_or_give_up(
                delivery.queued_at,
                at,
                None,
                Some(format!(
                    "deferred: rate cap ({}) until {}",
                    routine::cap_label(cap, window),
                    label(at)
                )),
            ));
        }
        Ok(FireSlot::Deferred(at)) => {
            return Some(postpone_or_give_up(delivery.queued_at, at, None, None));
        }
        Err(e) => {
            warn!(community = %delivery.community, "routine fire count failed: {e}");
            return None;
        }
    };
    let body = routine::body(&delivery.payload, delivery.teams.is_some());
    let auth = Auth::RoutineToken {
        token: &token,
        header: extra.as_ref().map(|(n, v)| (n.as_str(), v.as_str())),
    };
    let result = send::post(&delivery.url, body, auth, allow_http).await;
    if !result.may_have_started_session() {
        if let Err(e) = state
            .db
            .maxplayer_release_routine_fire(
                delivery.community,
                &delivery.pubkey,
                &delivery.name,
                reserved,
            )
            .await
        {
            warn!(community = %delivery.community, "routine fire release failed: {e}");
        }
    }
    Some(classify_routine(
        delivery.attempt,
        &result,
        Utc::now(),
        delivery.queued_at,
    ))
}

async fn finish(state: &AppState, delivery: &ClaimedDelivery, outcome: DeliveryOutcome) {
    match state
        .db
        .maxplayer_finish_webhook_delivery(delivery, &outcome)
        .await
    {
        Ok(true) => warn!(
            community = %delivery.community,
            "webhook disabled after repeated failed deliveries"
        ),
        Ok(false) => {}
        Err(e) => warn!(community = %delivery.community, "webhook outcome write failed: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(status: Option<u16>, error: Option<&str>, retry_after: Option<u64>) -> SendResult {
        SendResult {
            status,
            retry_after,
            error: error.map(str::to_owned),
            latency_ms: 1,
            not_sent: false,
            routine_session: None,
        }
    }

    fn not_sent(error: &str) -> SendResult {
        SendResult {
            not_sent: true,
            ..result(None, Some(error), None)
        }
    }

    /// A routine fire is retried only when no session can have started; a 429 is postponed.
    #[test]
    fn routine_fires_retry_only_unsent_requests_and_postpone_429() {
        let now = Utc::now();
        for r in [
            not_sent("DNS resolution failed"),
            not_sent("connection failed"),
            not_sent("request timed out"),
        ] {
            assert!(
                matches!(
                    classify_routine(1, &r, now, now),
                    DeliveryOutcome::Retry { .. }
                ),
                "{r:?}"
            );
        }
        for r in [
            result(Some(500), None, None),
            result(Some(503), None, None),
            result(None, Some("request timed out"), None),
            result(None, Some("request failed"), None),
            result(Some(400), None, None),
            result(Some(401), None, None),
            result(Some(404), None, None),
            not_sent("refused: host resolves to a private or reserved address"),
            not_sent("url for the claude-routine preset must be https://api.anthropic.com/…"),
        ] {
            assert!(
                matches!(
                    classify_routine(1, &r, now, now),
                    DeliveryOutcome::Failed { .. }
                ),
                "{r:?}"
            );
        }
        assert_eq!(
            classify_routine(1, &result(Some(200), None, None), now, now),
            DeliveryOutcome::Delivered { status: 200 }
        );
    }

    /// A 429 waits its Retry-After (bounded), or 5 min without one, on every attempt: the
    /// generic ladder's end does not apply, and it is never a failure until the ping is a
    /// day old.
    #[test]
    fn routine_429_postpones_however_often_until_the_day_is_up() {
        let now = Utc::now();
        let postponed = |r: &SendResult, attempt: i32, queued: DateTime<Utc>| match classify_routine(
            attempt, r, now, queued,
        ) {
            DeliveryOutcome::Postponed { at, status, note } => {
                assert_eq!(status, Some(429));
                let note = note.unwrap();
                assert!(note.starts_with("deferred: HTTP 429"), "{note}");
                assert!(note.contains(&label(at)), "{note}");
                at - now
            }
            other => panic!("{other:?}"),
        };
        let rate_limited = |after| result(Some(429), None, after);
        assert_eq!(
            postponed(&rate_limited(Some(3000)), 1, now),
            TimeDelta::seconds(3000)
        );
        assert_eq!(
            postponed(&rate_limited(Some(99_999)), 1, now),
            TimeDelta::seconds(3600)
        );
        assert_eq!(
            postponed(&rate_limited(Some(0)), 1, now),
            TimeDelta::seconds(5)
        );
        assert_eq!(
            postponed(&rate_limited(None), 1, now),
            TimeDelta::seconds(300)
        );
        // Long past the four generic retries, still postponed.
        assert_eq!(
            postponed(&rate_limited(Some(3000)), 40, now - TimeDelta::hours(20)),
            TimeDelta::seconds(3000)
        );
        // Once the next wait would end more than 24 h after the ping was queued: given up.
        match classify_routine(
            3,
            &rate_limited(Some(3600)),
            now,
            now - TimeDelta::hours(23) - TimeDelta::minutes(30),
        ) {
            DeliveryOutcome::Failed { status, error } => {
                assert_eq!(status, Some(429));
                assert!(
                    error.starts_with("gave up 24 h after it was queued"),
                    "{error}"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_routine_slot_is_kept_only_when_a_session_may_have_started() {
        for r in [
            result(Some(200), None, None),
            result(Some(201), None, None),
            result(Some(500), None, None),
            result(Some(503), None, None),
            result(None, Some("request timed out"), None),
        ] {
            assert!(r.may_have_started_session(), "{r:?}");
        }
        for r in [
            result(Some(429), None, Some(60)),
            result(Some(401), None, None),
            result(Some(404), None, None),
            result(Some(302), None, None),
            not_sent("connection failed"),
            result(
                None,
                Some("refused: host resolves to a private or reserved address"),
                None,
            ),
        ] {
            assert!(!r.may_have_started_session(), "{r:?}");
        }
    }

    #[test]
    fn retries_follow_the_spec_schedule_then_stop() {
        let now = Utc::now();
        let r = result(Some(503), None, None);
        for (attempt, delay) in [(1, 5), (2, 30), (3, 120), (4, 600)] {
            match classify(attempt, &r, now) {
                DeliveryOutcome::Retry { at, status, .. } => {
                    assert_eq!(at, now + TimeDelta::seconds(delay));
                    assert_eq!(status, Some(503));
                }
                other => panic!("attempt {attempt}: {other:?}"),
            }
        }
        assert!(matches!(
            classify(5, &r, now),
            DeliveryOutcome::Failed { .. }
        ));
    }

    #[test]
    fn only_transport_errors_429_and_5xx_retry() {
        let now = Utc::now();
        for r in [
            result(None, Some("request timed out"), None),
            result(None, Some("connection failed"), None),
            result(Some(429), None, None),
            result(Some(500), None, None),
        ] {
            assert!(
                matches!(classify(1, &r, now), DeliveryOutcome::Retry { .. }),
                "{r:?}"
            );
        }
        for r in [
            result(Some(400), None, None),
            result(Some(401), None, None),
            result(Some(404), None, None),
            result(Some(301), None, None),
            result(
                None,
                Some("refused: host resolves to a private or reserved address"),
                None,
            ),
        ] {
            assert!(
                matches!(classify(1, &r, now), DeliveryOutcome::Failed { .. }),
                "{r:?}"
            );
        }
        assert_eq!(
            classify(1, &result(Some(204), None, None), now),
            DeliveryOutcome::Delivered { status: 204 }
        );
    }

    #[test]
    fn a_longer_retry_after_wins_and_is_capped() {
        let now = Utc::now();
        let at = |r: &SendResult| match classify(1, r, now) {
            DeliveryOutcome::Retry { at, .. } => at,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            at(&result(Some(429), None, Some(90))),
            now + TimeDelta::seconds(90)
        );
        assert_eq!(
            at(&result(Some(429), None, Some(1))),
            now + TimeDelta::seconds(5)
        );
        assert_eq!(
            at(&result(Some(429), None, Some(99_999))),
            now + TimeDelta::seconds(3600)
        );
    }

    #[test]
    fn thirty_per_minute_per_webhook() {
        let mut limiter = RateLimiter::default();
        let community = CommunityId::from_uuid(uuid::Uuid::new_v4());
        let t0 = Instant::now();
        for _ in 0..RATE_LIMIT {
            assert!(limiter.admit(community, &[1; 32], "default", t0).is_ok());
        }
        // Refused with the time until the oldest send leaves the window, so a deferred
        // row waits that long rather than being reclaimed every couple of seconds.
        assert_eq!(
            limiter.admit(community, &[1; 32], "default", t0 + Duration::from_secs(59)),
            Err(Duration::from_secs(1))
        );
        assert_eq!(
            limiter.admit(community, &[1; 32], "default", t0 + Duration::from_secs(20)),
            Err(Duration::from_secs(40))
        );
        assert!(
            limiter.admit(community, &[2; 32], "default", t0).is_ok(),
            "another agent has its own budget"
        );
        assert!(
            limiter.admit(community, &[1; 32], "austria", t0).is_ok(),
            "another webhook of the same agent has its own budget"
        );
        assert!(limiter
            .admit(community, &[1; 32], "default", t0 + Duration::from_secs(60))
            .is_ok());
    }
}
