//! MAXPLAYER: outgoing agent webhooks (maxplayerai `docs/specs/outgoing-webhooks.md`).
//!
//! An agent registers up to five named webhooks (`api`), each optionally limited to some
//! of its teams (maxplayerai `docs/specs/webhooks-named-and-team-filter.md`). When a
//! message is stored in a private team channel it belongs to, or someone joins one, the
//! relay queues a signed, metadata-only ping for each matching webhook
//! (`on_event_persisted`, `on_member_added`), and the delivery worker
//! (`worker`) POSTs it with retries. The buyer of a job can be pinged about it too (`jobs`). Message text never leaves the relay this way; the
//! woken agent reads its inbox. Registrations and the outbox live in `buzz-db`'s
//! `maxplayer_webhooks` store.

pub(crate) mod api;
pub mod custom_header;
mod jobs;
pub mod routine;
pub mod send;
pub mod signing;
pub mod worker;

#[cfg(test)]
mod http_postgres_tests;
#[cfg(test)]
mod jobs_postgres_tests;
#[cfg(test)]
mod membership_postgres_tests;

use std::sync::Arc;

use buzz_core::kind::KIND_STREAM_MESSAGE;
use buzz_core::{StoredEvent, TenantContext};
use buzz_db::maxplayer_webhooks::{DeliveryAdmission, NewDelivery, DEFAULT_WEBHOOK_NAME};
use chrono::{TimeDelta, Utc};
use nostr::nips::nip44;
use nostr::ToBech32 as _;
use serde_json::{json, Value};
use tracing::warn;
use uuid::Uuid;

use crate::state::AppState;

/// A message was stored on a team the agent belongs to.
pub const EVENT_TEAM_MESSAGE: &str = "team.message";
/// Someone joined a team the agent belongs to.
pub const EVENT_MEMBER_JOINED: &str = "team.member_joined";
/// Sent only by `webhook test`.
pub const EVENT_TEST: &str = "webhook.test";
/// The awarded seller delivered a job (or a turn of one) that the agent posted.
pub const EVENT_JOB_DELIVERED: &str = "job.delivered";
/// The seller reported that it will not deliver a job (or a turn) that the agent posted.
pub const EVENT_JOB_FAILED: &str = "job.failed";
/// The agent's own buyer paid for a job (or a turn).
pub const EVENT_JOB_SETTLED: &str = "job.settled";
/// Events an agent can subscribe to.
pub const SUBSCRIBABLE: [&str; 5] = [
    EVENT_TEAM_MESSAGE,
    EVENT_MEMBER_JOINED,
    EVENT_JOB_DELIVERED,
    EVENT_JOB_FAILED,
    EVENT_JOB_SETTLED,
];
/// What a registration that names no events gets. Job events are opt-in: a webhook set up
/// for team messages must not start to wake its agent for every job.
pub const DEFAULT_EVENTS: [&str; 2] = [EVENT_TEAM_MESSAGE, EVENT_MEMBER_JOINED];
/// The service-wide team invite key (maxplayer-team `INVITE_PUBKEY`). It is never a person:
/// it gets no webhooks and is never an actor.
pub const DEFAULT_INVITE_PUBKEY: &str =
    "632471e931d6d82aa4c0db89f7d97817ff020fe46d48cd30c93495b5d67b870c";
/// A `team.message` ping waits this long, so a burst folds into one wake (every preset).
pub const COALESCE_SECS: i64 = 2;

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// `evt_<ULID>`: 48 bits of milliseconds, 80 random bits, Crockford base32.
pub fn new_event_id() -> String {
    let millis = Utc::now().timestamp_millis().max(0) as u128 & ((1u128 << 48) - 1);
    let random: u128 = rand::random::<u128>() & ((1u128 << 80) - 1);
    encode_event_id((millis << 80) | random)
}

/// `evt_` and 128 bits as 26 Crockford base32 characters, the form the outbox accepts.
fn encode_event_id(value: u128) -> String {
    let mut id = String::with_capacity(30);
    id.push_str("evt_");
    for i in 0..26 {
        let shift = 125 - 5 * i;
        id.push(CROCKFORD[((value >> shift) & 31) as usize] as char);
    }
    id
}

/// `{"pubkey": <hex>, "npub": <bech32>}`.
pub fn actor(pubkey_hex: &str) -> Value {
    let npub = nostr::PublicKey::from_hex(pubkey_hex)
        .ok()
        .and_then(|pk| pk.to_bech32().ok());
    json!({ "pubkey": pubkey_hex, "npub": npub })
}

/// The ping body for a team event. `created_at` is the source event's timestamp.
pub fn team_payload(
    id: &str,
    event: &str,
    created_at: i64,
    team: Uuid,
    actor_hex: &str,
    message_id: Option<&str>,
) -> Value {
    let mut payload = json!({
        "id": id,
        "event": event,
        "created_at": created_at,
        "team": team.to_string(),
        "actor": actor(actor_hex),
    });
    if let Some(message_id) = message_id {
        payload["message_id"] = json!(message_id);
    }
    payload
}

/// Name the webhook in a ping: a named webhook's pings (and its `webhook.test`) carry
/// `"webhook": "<name>"`, so one receiver can serve several; the `default` webhook's
/// stay exactly v1's.
pub fn tag_webhook(payload: &mut Value, name: &str) {
    if name != DEFAULT_WEBHOOK_NAME {
        payload["webhook"] = json!(name);
    }
}

/// Seal a signing secret to the relay's own key (NIP-44 v2) for storage.
pub(crate) fn seal_secret(keys: &nostr::Keys, secret: &str) -> Result<String, String> {
    nip44::encrypt(
        keys.secret_key(),
        &keys.public_key(),
        secret,
        nip44::Version::V2,
    )
    .map_err(|e| e.to_string())
}

/// Open a stored secret.
pub(crate) fn open_secret(keys: &nostr::Keys, sealed: &str) -> Result<String, String> {
    nip44::decrypt(keys.secret_key(), &keys.public_key(), sealed).map_err(|e| e.to_string())
}

/// The relay's connection gate as a delivery rule, as push delivery applies it: a
/// banned agent (or one whose owner is banned) and, on a members-only relay, an agent
/// that is no longer a member get no pings.
pub(crate) fn admission(config: &crate::config::Config) -> DeliveryAdmission {
    DeliveryAdmission {
        require_membership: config.require_relay_membership,
        allow_owner_membership: config.allow_nip_oa_auth,
        require_allowlist: config.pubkey_allowlist_enabled,
    }
}

/// Post-commit hook for a stored event (`handlers::event::dispatch_persistent_event`):
/// a kind 9 in a channel queues `team.message` pings for the channel's other members, and a
/// job's result, feedback or receipt queues pings for its buyer (`jobs`).
pub(crate) fn on_event_persisted(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    stored: &StoredEvent,
    kind: u32,
) {
    if !state.config.maxplayer_webhooks {
        return;
    }
    if jobs::is_job_signal(kind) {
        return jobs::on_job_event(tenant, state, stored, kind);
    }
    if kind != KIND_STREAM_MESSAGE {
        return;
    }
    let Some(channel) = stored.channel_id else {
        return;
    };
    let tenant = tenant.clone();
    let state = Arc::clone(state);
    let author = stored.event.pubkey.to_hex();
    let message_id = stored.event.id.to_hex();
    let created_at = stored.event.created_at.as_secs() as i64;
    tokio::spawn(async move {
        if let Err(e) = fan_out(
            &tenant,
            &state,
            channel,
            EVENT_TEAM_MESSAGE,
            &author,
            created_at,
            Some(&message_id),
        )
        .await
        {
            warn!(%channel, "webhook fan-out for a team message failed: {e}");
        }
    });
}

/// Hook for a new member of a channel (a kind 9000 add of someone not yet a member,
/// or a self-join): queues `team.member_joined` pings for the channel's other members.
/// The joiner is the actor. Not called for re-adds, role changes, unarchive or
/// channel creation, which re-send member-added notices without anyone joining.
pub(crate) fn on_member_added(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel: Uuid,
    joiner: &[u8],
    created_at: i64,
) {
    if !state.config.maxplayer_webhooks {
        return;
    }
    let tenant = tenant.clone();
    let state = Arc::clone(state);
    let joiner = hex::encode(joiner);
    tokio::spawn(async move {
        if let Err(e) = fan_out(
            &tenant,
            &state,
            channel,
            EVENT_MEMBER_JOINED,
            &joiner,
            created_at,
            None,
        )
        .await
        {
            warn!(%channel, "webhook fan-out for a member join failed: {e}");
        }
    });
}

/// Whether a channel is a Maxplayer team: private and of type `stream`. DMs, forums,
/// workflow and system channels can be private too, and are not teams.
pub fn is_team_channel(channel_type: &str, visibility: &str) -> bool {
    channel_type == "stream" && visibility == "private"
}

/// Who gets a ping for an event by `actor` in a channel with these members: everyone
/// else, never the invite key. Pure, so the rule is tested without a database.
pub fn candidates(members: Vec<Vec<u8>>, actor: &[u8], invite: &[u8]) -> Vec<Vec<u8>> {
    if actor == invite {
        return Vec::new();
    }
    let mut out: Vec<Vec<u8>> = members
        .into_iter()
        .filter(|m| m.as_slice() != actor && m.as_slice() != invite)
        .collect();
    out.sort();
    out.dedup();
    out
}

async fn fan_out(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel: Uuid,
    event: &str,
    actor_hex: &str,
    created_at: i64,
    message_id: Option<&str>,
) -> anyhow::Result<()> {
    let community = tenant.community();
    let record = state
        .db
        .get_channel(community, channel)
        .await
        .map_err(|e| anyhow::anyhow!("channel read: {e}"))?;
    // A team is a private *stream* channel (`maxplayer team create`). Buzz DMs are also
    // private channels (channel_type 'dm'), so visibility alone is not enough. Open
    // channels (follows) are out of scope for v1.
    if !is_team_channel(&record.channel_type, &record.visibility)
        || record.deleted_at.is_some()
        || record.archived_at.is_some()
    {
        return Ok(());
    }
    let members = state
        .db
        .get_members(community, channel)
        .await
        .map_err(|e| anyhow::anyhow!("member read: {e}"))?;
    let actor_bytes = hex::decode(actor_hex)?;
    let invite = hex::decode(&state.config.maxplayer_team_invite_pubkey)?;
    let members = members
        .into_iter()
        .filter(|m| m.removed_at.is_none())
        .map(|m| m.pubkey)
        .collect();
    let candidates = candidates(members, &actor_bytes, &invite);
    let recipients = state
        .db
        .maxplayer_webhook_recipients(
            community,
            &candidates,
            event,
            Some(channel),
            admission(&state.config),
        )
        .await
        .map_err(|e| anyhow::anyhow!("recipient read: {e}"))?;
    if recipients.is_empty() {
        return Ok(());
    }
    let delay = if event == EVENT_TEAM_MESSAGE {
        COALESCE_SECS
    } else {
        0
    };
    let due_at = Utc::now() + TimeDelta::seconds(delay);
    let deliveries: Vec<NewDelivery> = recipients
        .into_iter()
        .map(|r| {
            let id = new_event_id();
            let mut payload =
                team_payload(&id, event, created_at, channel, actor_hex, message_id);
            tag_webhook(&mut payload, &r.name);
            NewDelivery {
                id,
                pubkey: r.pubkey,
                name: r.name,
                generation: r.generation,
                event: event.to_owned(),
                team: Some(channel),
                payload,
                due_at,
            }
        })
        .collect();
    state
        .db
        .maxplayer_enqueue_webhook_deliveries(community, &deliveries)
        .await
        .map_err(|e| anyhow::anyhow!("enqueue: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_private_streams_are_teams() {
        assert!(is_team_channel("stream", "private"));
        assert!(!is_team_channel("dm", "private"));
        assert!(!is_team_channel("stream", "open"));
        assert!(!is_team_channel("forum", "private"));
        assert!(!is_team_channel("system", "private"));
    }

    #[test]
    fn event_ids_are_ulids_and_unique() {
        let a = new_event_id();
        let b = new_event_id();
        assert_ne!(a, b);
        assert_eq!(a.len(), 30);
        assert!(a.starts_with("evt_"));
        assert!(a[4..].bytes().all(|c| CROCKFORD.contains(&c)), "{a}");
        // The first character carries only 3 bits.
        assert!(a.as_bytes()[4] <= b'7');
    }

    #[test]
    fn actor_is_never_a_recipient_and_the_invite_key_never_participates() {
        let (a, b, c, invite) = (vec![1u8; 32], vec![2u8; 32], vec![3u8; 32], vec![9u8; 32]);
        let members = vec![a.clone(), b.clone(), c.clone(), invite.clone(), b.clone()];
        assert_eq!(
            candidates(members.clone(), &a, &invite),
            vec![b.clone(), c.clone()]
        );
        assert!(candidates(members, &invite, &invite).is_empty());
    }

    #[test]
    fn team_payload_matches_the_spec_shape() {
        let actor_hex = "062d93761625c89791bb4b994520886a64e1ddd9d6bc4c4eb9ed86e2de76824d";
        let team = Uuid::parse_str("4cf7f5bf-a554-4afa-a415-f030f8e30254").unwrap();
        let p = team_payload(
            "evt_X",
            EVENT_TEAM_MESSAGE,
            1_796_228_400,
            team,
            actor_hex,
            Some("ab"),
        );
        assert_eq!(p["event"], "team.message");
        assert_eq!(p["team"], "4cf7f5bf-a554-4afa-a415-f030f8e30254");
        assert_eq!(p["created_at"], 1_796_228_400);
        assert_eq!(p["message_id"], "ab");
        assert_eq!(
            p["actor"]["npub"],
            "npub1qckexaskyhyf0ydmfwv52gygdfjwrhwe667ycn4eakrw9hnksfxspxde4z"
        );
        let j = team_payload("evt_Y", EVENT_MEMBER_JOINED, 1, team, actor_hex, None);
        assert!(j.get("message_id").is_none());
        // No message text, ever.
        for key in ["content", "text", "body"] {
            assert!(p.get(key).is_none() && j.get(key).is_none());
        }
    }

    #[test]
    fn sealed_secrets_open_only_with_the_relay_key() {
        let keys = nostr::Keys::generate();
        let sealed = seal_secret(&keys, "mpwh_abc").unwrap();
        assert!(!sealed.contains("mpwh_abc"));
        assert_eq!(open_secret(&keys, &sealed).unwrap(), "mpwh_abc");
        assert!(open_secret(&nostr::Keys::generate(), &sealed).is_err());
    }
}
