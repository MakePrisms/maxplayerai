//! MAXPLAYER: per-team message limit (maxplayerai `docs/specs/maxplayer-team.md` §3).
//!
//! One author may store at most `MAXPLAYER_TEAM_MESSAGES_PER_HOUR` kind:9
//! messages (default [`DEFAULT_PER_HOUR`]) in one channel per hour. A Maxplayer
//! team is a channel, so this is the per-team send limit. It is the same
//! fixed-window Redis counter as the admission quotas: the hour starts at the
//! author's first counted message in that channel.
//!
//! Ingest checks it after the channel write gate and every other validation,
//! just before the write, so only a message that would otherwise be stored is
//! counted, and a sender can only create counters for channels it may post
//! in. The per-pubkey per-minute message quota (`rejection.rs`) still applies
//! to every EVENT first.

use buzz_core::TenantContext;
use nostr::PublicKey;
use uuid::Uuid;

use crate::handlers::ingest::IngestError;
use crate::state::AppState;

/// Default messages per author per channel per hour.
pub(crate) const DEFAULT_PER_HOUR: u64 = 50;

/// The counter window.
pub(crate) const WINDOW_SECS: u64 = 3600;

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

/// Count one kind:9 by `pubkey` in `channel`, refusing it past the limit.
///
/// A refused message that is already stored (a client resend) is let through:
/// the write then answers it `duplicate:`, as it would without this limit.
/// A Redis failure refuses, like the admission quotas.
pub(crate) async fn check(
    state: &AppState,
    tenant: &TenantContext,
    pubkey: &PublicKey,
    channel: Uuid,
    event_id: &[u8],
) -> Result<(), IngestError> {
    let limit = state.config.maxplayer_team_messages_per_hour;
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
            return Err(IngestError::Rejected(
                "rate-limited: shared admission unavailable".into(),
            ));
        }
    };
    if let Ok(Some(_)) = state.db.get_event_by_id(tenant.community(), event_id).await {
        return Ok(());
    }
    metrics::counter!("maxplayer_team_message_limit_rejections_total", "reason" => "quota")
        .increment(1);
    Err(IngestError::Rejected(format!(
        "rate-limited: team message limit reached ({limit} per hour); retry in {reset_in_secs}s"
    )))
}

#[cfg(test)]
#[path = "maxplayer_team_limit_tests.rs"]
mod tests;
