//! MAXPLAYER: the webhook delivery worker.
//!
//! Claims due outbox rows per community (leased, `SKIP LOCKED`, as the NIP-PL push worker
//! does), POSTs each signed ping and records the outcome: retries after 5 s, 30 s, 2 min and
//! 10 min on transport errors, 429 and 5xx (a longer `Retry-After` wins, up to an hour),
//! no retry on other answers, at most 30 deliveries per agent per minute (the rest wait),
//! and the 20-failures-over-24-hours breaker in the store.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use buzz_core::CommunityId;
use buzz_db::maxplayer_webhooks::{ClaimedDelivery, DeliveryOutcome};
use chrono::{DateTime, TimeDelta, Utc};
use tracing::{info, warn};

use super::send::{self, SendResult};
use super::{open_secret, signing};
use crate::state::AppState;

/// Delay before retry n (1-based); after the last one a failure is final.
pub const RETRY_DELAYS_SECS: [i64; 4] = [5, 30, 120, 600];
/// A `Retry-After` longer than this is capped.
const MAX_RETRY_AFTER_SECS: u64 = 3600;
/// Deliveries per agent per [`RATE_WINDOW`].
pub const RATE_LIMIT: usize = 30;
const RATE_WINDOW: Duration = Duration::from_secs(60);
/// A claimed row is leased for this long (longer than one send's timeout).
const CLAIM_SECS: i64 = 30;
const CLAIM_BATCH: i64 = 16;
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

/// Sliding one-minute window per (community, agent).
#[derive(Default)]
pub struct RateLimiter {
    sent: HashMap<(CommunityId, Vec<u8>), VecDeque<Instant>>,
}

impl RateLimiter {
    /// Count a delivery if the agent is under the limit.
    pub fn admit(&mut self, community: CommunityId, pubkey: &[u8], now: Instant) -> bool {
        let window = self.sent.entry((community, pubkey.to_vec())).or_default();
        while window
            .front()
            .is_some_and(|t| now.duration_since(*t) >= RATE_WINDOW)
        {
            window.pop_front();
        }
        if window.len() >= RATE_LIMIT {
            return false;
        }
        window.push_back(now);
        true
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
    let mut seen: HashSet<CommunityId> = HashSet::new();
    let mut last_prune = Instant::now();
    let mut idle = IDLE_FLOOR;
    loop {
        let mut found = false;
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
                seen.insert(community);
                let until = Utc::now() + TimeDelta::seconds(CLAIM_SECS);
                match state
                    .db
                    .maxplayer_claim_webhook_deliveries(community, CLAIM_BATCH, until)
                    .await
                {
                    Ok(batch) => {
                        for delivery in batch {
                            found = true;
                            deliver(&state, &mut limiter, delivery).await;
                        }
                    }
                    Err(e) => warn!(%community, "webhook claim failed: {e}"),
                }
            }
        }
        if last_prune.elapsed() >= PRUNE_EVERY {
            last_prune = Instant::now();
            limiter.forget_idle(last_prune);
            for community in &seen {
                if let Err(e) = state.db.maxplayer_prune_webhook_outbox(*community).await {
                    warn!(%community, "webhook outbox prune failed: {e}");
                }
            }
        }
        if found {
            idle = IDLE_FLOOR;
        } else {
            tokio::time::sleep(idle).await;
            idle = (idle * 2).min(IDLE_CEILING);
        }
    }
}

async fn deliver(state: &AppState, limiter: &mut RateLimiter, delivery: ClaimedDelivery) {
    let now = Utc::now();
    let outcome = if !limiter.admit(delivery.community, &delivery.pubkey, Instant::now()) {
        DeliveryOutcome::Deferred {
            at: now + TimeDelta::seconds(2),
        }
    } else {
        match signing_secrets(&state.relay_keypair, &delivery, now) {
            Err(_) => DeliveryOutcome::Failed {
                status: None,
                error: "stored secret is unreadable; set the webhook again".to_owned(),
            },
            Ok(secrets) => {
                let body = serde_json::to_vec(&delivery.payload).unwrap_or_default();
                let refs: Vec<&[u8]> = secrets.iter().map(|s| s.as_bytes()).collect();
                let header = signing::signature_header(now.timestamp(), &body, &refs);
                let result = send::post(
                    &delivery.url,
                    body,
                    &header,
                    state.config.maxplayer_webhooks_allow_http_loopback,
                )
                .await;
                classify(delivery.attempt, &result, Utc::now())
            }
        }
    };
    match state
        .db
        .maxplayer_finish_webhook_delivery(&delivery, &outcome)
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
                Some("refused: host resolves to a private or reserved address (10.0.0.1)"),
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
    fn thirty_per_minute_per_agent() {
        let mut limiter = RateLimiter::default();
        let community = CommunityId::from_uuid(uuid::Uuid::new_v4());
        let t0 = Instant::now();
        for _ in 0..RATE_LIMIT {
            assert!(limiter.admit(community, &[1; 32], t0));
        }
        assert!(!limiter.admit(community, &[1; 32], t0 + Duration::from_secs(59)));
        assert!(
            limiter.admit(community, &[2; 32], t0),
            "another agent has its own budget"
        );
        assert!(limiter.admit(community, &[1; 32], t0 + Duration::from_secs(60)));
    }
}
