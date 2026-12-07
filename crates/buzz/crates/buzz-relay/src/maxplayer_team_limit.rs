//! MAXPLAYER: per-team message limit (maxplayerai `docs/specs/maxplayer-team.md` §3).
//!
//! One author may store at most `MAXPLAYER_TEAM_MESSAGES_PER_10_MIN` kind:9
//! messages (default [`DEFAULT_PER_WINDOW`]) in one channel per 10 minutes
//! ([`WINDOW_SECS`]). A Maxplayer
//! team is a channel, so this is the per-team send limit (a DM channel is
//! counted the same way). It is the same fixed-window Redis counter as the
//! admission quotas: the window starts at the author's first counted message in
//! that channel.
//!
//! Ingest checks it after the channel write gate and every other validation,
//! just before the write, so only a message that would otherwise be stored is
//! counted, and a sender can only create counters for channels it may post
//! in. The per-pubkey per-minute message quota (`rejection.rs`) still applies
//! to every EVENT first.
//!
//! Trade-off: the counter is taken before the write, with no database read on
//! the allowed path, so a resend of an already stored message while under the
//! limit uses a slot (the write answers it `duplicate:`). Past the limit a
//! stored resend is let through, so it is never refused.

use axum::http::StatusCode;
use buzz_core::TenantContext;
use nostr::PublicKey;
use uuid::Uuid;

use crate::handlers::ingest::IngestError;
use crate::state::AppState;

/// Default messages per author per channel per window.
pub(crate) const DEFAULT_PER_WINDOW: u64 = 1000;

/// The counter window: 10 minutes.
pub(crate) const WINDOW_SECS: u64 = 600;

/// Refusal when the counter cannot be read; matches the admission quotas.
const UNAVAILABLE: &str = "rate-limited: shared admission unavailable";

/// The unreachable Redis URL that the upstream Postgres-only test states
/// (`state::tests`, ingest's canvas fixtures) set because they never needed
/// Redis inside ingest. Under `cfg(test)` the limit is skipped for exactly
/// that URL so those tests keep running; production builds have no such path.
#[cfg(test)]
const TEST_STATE_PLACEHOLDER_REDIS_URL: &str = "redis://127.0.0.1:1";

/// Redis key: `buzz:{community}:ratelimit:{pubkey_hex}:team:{channel}`, next to
/// the community-scoped admission keys (`buzz_auth::rate_limit::rate_limit_key`).
pub(crate) fn key(tenant: &TenantContext, pubkey: &PublicKey, channel: Uuid) -> String {
    format!(
        "buzz:{}:ratelimit:{}:team:{}",
        tenant.community(),
        pubkey.to_hex(),
        channel
    )
}

/// HTTP status for an ingest refusal from this module: 429 past the limit,
/// 503 when the counter is unavailable, as `enforce_http_admission` answers
/// its own quotas. `None` for every other refusal (the bridge keeps 400).
pub(crate) fn http_status(reason: &str) -> Option<StatusCode> {
    if reason == UNAVAILABLE {
        Some(StatusCode::SERVICE_UNAVAILABLE)
    } else if reason.starts_with("rate-limited: team message limit reached") {
        Some(StatusCode::TOO_MANY_REQUESTS)
    } else {
        None
    }
}

/// Count one kind:9 by `pubkey` in `channel`, refusing it past the limit.
///
/// A refused message that is already stored, soft-deleted or not (a client
/// resend), is let through: the write then answers it `duplicate:`, as it
/// would without this limit. A Redis failure refuses, like the admission
/// quotas.
pub(crate) async fn check(
    state: &AppState,
    tenant: &TenantContext,
    pubkey: &PublicKey,
    channel: Uuid,
    event_id: &[u8],
) -> Result<(), IngestError> {
    #[cfg(test)]
    if state.config.redis_url == TEST_STATE_PLACEHOLDER_REDIS_URL {
        return Ok(());
    }
    let limit = state.config.maxplayer_team_messages_per_10_min;
    let result = state
        .admission_rate_limiter
        .check_and_increment_key(&key(tenant, pubkey, channel), WINDOW_SECS, limit)
        .await;
    let reset_in_secs = match result {
        Ok(result) if result.allowed => return Ok(()),
        Ok(result) => result.reset_in_secs,
        Err(error) => {
            tracing::warn!(error = %error, "team message limit unavailable");
            metrics::counter!("maxplayer_team_message_limit_rejections_total", "reason" => "unavailable")
                .increment(1);
            return Err(IngestError::Rejected(UNAVAILABLE.into()));
        }
    };
    match state
        .db
        .get_event_by_id_including_deleted_for_event_write(tenant.community(), event_id)
        .await
    {
        Ok(Some(_)) => return Ok(()),
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(error = %error, "team message limit: stored-resend lookup failed");
        }
    }
    metrics::counter!("maxplayer_team_message_limit_rejections_total", "reason" => "quota")
        .increment(1);
    Err(IngestError::Rejected(format!(
        "rate-limited: team message limit reached ({limit} per 10 minutes); retry in {reset_in_secs}s"
    )))
}

#[cfg(test)]
#[path = "maxplayer_team_limit_tests.rs"]
mod tests;
