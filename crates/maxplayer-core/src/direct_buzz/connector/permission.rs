//! Offline NIP-CL public discovery, NOT authorization or evidence of relay storage.
//! No transport, seller signer or credentials. Only verifier-owned state crosses a round trip.
use super::*;
use crate::direct_buzz::identity;
use nostr_sdk::prelude::{Timestamp, UnsignedEvent};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

struct Pin {
    host: String,
    community: Uuid,
    relay: PublicKey,
}

// Never deserialize or clone pending state. Drop on cancellation/session change.
struct PendingLookup<'a> {
    pin: &'a Pin,
    request: EventId,
    start: u64,
    requester: PublicKey,
    subject: PublicKey,
    room: Uuid,
    source: EventId,
}

impl Pin {
    // Caller pins the hosted slug, UUID and signing key independently of the seller.
    fn hosted(slug: &str, community: Uuid, relay: PublicKey) -> Option<Self> {
        if community.is_nil() {
            return None;
        }
        Some(Self {
            host: identity::host(slug).ok()?,
            community,
            relay,
        })
    }

    // A participating seller would locally reconstruct and sign ONLY this narrow
    // template and fetch the projection itself. Its signed response can be forwarded.
    fn begin(
        &self,
        stream: &Stream,
        buyer: PublicKey,
        event: &Event,
        now: u64,
    ) -> Option<(PendingLookup<'_>, UnsignedEvent, String)> {
        let source = stream.question(event)?.source();
        if event.pubkey != buyer || now.checked_sub(event.created_at.as_secs())? > 120 {
            return None;
        }
        let body =
            json!([{"kinds":[39009],"#p":[buyer.to_hex()],"#t":["stream"],"membership_public":1}])
                .to_string();
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce).ok()?;
        let mut auth = EventBuilder::new(Kind::HttpAuth, "")
            .custom_created_at(Timestamp::from(now))
            .tags([
                Tag::parse(["u", &format!("https://{}/query", self.host)]).ok()?,
                Tag::parse(["method", "POST"]).ok()?,
                Tag::parse(["payload", &hex::encode(Sha256::digest(body.as_bytes()))]).ok()?,
                Tag::parse(["challenge", &hex::encode(nonce)]).ok()?,
                Tag::parse(["e", &source.to_hex()]).ok()?,
            ])
            .build(stream.agent);
        let pending = PendingLookup {
            pin: self,
            request: auth.id(),
            start: now,
            requester: stream.agent,
            subject: buyer,
            room: stream.channel,
            source,
        };
        Some((pending, auth, body))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    membership_public: u8,
    event: Event,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Projection {
    version: u8,
    scope: String,
    community_id: String,
    host: String,
    requester: String,
    subject: String,
    request_id: String,
    types: Vec<String>,
    complete: bool,
    snapshot_id: String,
    channels: Vec<Channel>,
}

// Declaration order is the NIP-CL snapshot identity order.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Channel {
    id: String,
    role: String,
    channel_type: String,
    visibility: String,
    archived: bool,
}

impl PendingLookup<'_> {
    // Consume even on failure. Return only the locally correlated event ID.
    fn finish(self, bytes: &[u8], now: u64) -> Option<EventId> {
        if bytes.len() > 2_097_152 || now.checked_sub(self.start)? > 30 {
            return None;
        }
        let envelope: Envelope = serde_json::from_slice(bytes).ok()?;
        let event = envelope.event;
        let request = self.request.to_hex();
        let subject = self.subject.to_hex();
        if envelope.membership_public != 1
            || event.kind.as_u16() != 39009
            || event.pubkey != self.pin.relay
            || !(self.start..=now).contains(&event.created_at.as_secs())
            || !event.tags.iter().map(|t| t.as_slice()).eq([
                ["d".to_string(), request.clone()].as_slice(),
                ["p".to_string(), subject.clone()].as_slice(),
            ])
        {
            return None;
        }
        event.verify().ok()?;
        let p: Projection = serde_json::from_str(&event.content).ok()?;
        if p.version != 1
            || p.scope != "public"
            || !p.complete
            || p.host != self.pin.host
            || p.community_id != self.pin.community.to_string()
            || p.requester != self.requester.to_hex()
            || p.subject != subject
            || p.request_id != request
            || p.types != ["stream"]
            || p.channels.len() > 4096
            || p.channels.windows(2).any(|w| w[0].id >= w[1].id)
        {
            return None;
        }
        let mut found = false;
        for c in &p.channels {
            let id = Uuid::parse_str(&c.id).ok()?;
            if id.is_nil()
                || id.to_string() != c.id
                || c.channel_type != "stream"
                || c.visibility != "open"
                || !matches!(
                    c.role.as_str(),
                    "owner" | "admin" | "member" | "bot" | "guest"
                )
            {
                return None;
            }
            found |= id == self.room && !c.archived;
        }
        let data = serde_json::to_vec(&(
            "nip-cl-public-membership-v1",
            p.community_id,
            p.subject,
            p.types,
            p.channels,
        ))
        .ok()?;
        (found && p.snapshot_id == hex::encode(Sha256::digest(data))).then_some(self.source)
    }
}

#[cfg(test)]
mod tests;
