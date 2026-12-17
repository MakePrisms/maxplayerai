//! Native Buzz reply v1. This is a second signature, not a reinterpretation
//! of a marketplace result. No transport, membership or payment authority.
//! Only use after negotiated private delivery; never publish the draft as a job.

pub mod buyer;
pub mod delivery;
pub(crate) mod route;
pub(crate) mod turn;

use crate::gateway::{EventDraft, TagSpec};
use crate::kinds::TEAM_MESSAGE_KIND;
use nostr_sdk::prelude::{Event, EventId, PublicKey, Timestamp};
use std::num::NonZeroU32;
use uuid::Uuid;

/// Derive from the verified request, award and session state, never from
/// the candidate reply. The channel must belong to the configured community.
pub struct ReplyBinding {
    pub channel: Uuid,
    pub parent: EventId,
    pub recipient: PublicKey,
    pub seller: PublicKey,
    pub offer: EventId,
    pub turn: NonZeroU32,
}

impl ReplyBinding {
    fn tags(&self) -> [TagSpec; 4] {
        [
            TagSpec(vec!["h".into(), self.channel.to_string()]),
            TagSpec(vec![
                "e".into(),
                self.parent.to_hex(),
                "".into(),
                "reply".into(),
            ]),
            TagSpec(vec!["p".into(), self.recipient.to_hex()]),
            TagSpec(vec![
                "maxplayer-reply-v1".into(),
                self.offer.to_hex(),
                self.turn.to_string(),
            ]),
        ]
    }

    /// For the serialized seller signer. No buyer-supplied tags or event kind.
    pub fn draft(&self, answer: &str) -> EventDraft {
        EventDraft::new(TEAM_MESSAGE_KIND, self.tags().into(), answer)
    }

    /// Match the exact reviewed plaintext and routing tuple. The caller
    /// supplies the allowed signing window, not the seller. Replay protection,
    /// community scope and permission checks still belong to the caller.
    #[must_use]
    pub fn verifies(
        &self,
        reply: &Event,
        reviewed_answer: &str,
        earliest: Timestamp,
        latest: Timestamp,
    ) -> bool {
        reply.kind.as_u16() == TEAM_MESSAGE_KIND
            && reply.pubkey == self.seller
            && (earliest..=latest).contains(&reply.created_at)
            && reply.content == reviewed_answer
            && reply
                .tags
                .iter()
                .map(|t| t.as_slice())
                .eq(self.tags().iter().map(|t| t.0.as_slice()))
            && reply.verify().is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_sdk::prelude::Keys;

    fn binding(keys: &Keys) -> ReplyBinding {
        ReplyBinding {
            channel: Uuid::from_u128(1),
            parent: EventId::from_byte_array([2; 32]),
            recipient: Keys::generate().public_key(),
            seller: keys.public_key(),
            offer: EventId::from_byte_array([3; 32]),
            turn: NonZeroU32::MIN,
        }
    }

    fn sign(keys: &Keys, draft: EventDraft) -> Event {
        crate::gateway::nostr::event_builder(&draft)
            .unwrap()
            .custom_created_at(Timestamp::from(100))
            .sign_with_keys(keys)
            .unwrap()
    }

    fn accepts(b: &ReplyBinding, event: &Event) -> bool {
        b.verifies(event, "42", Timestamp::from(99), Timestamp::from(101))
    }

    #[test]
    fn native_wire_and_signing_window() {
        let keys = Keys::generate();
        let b = binding(&keys);
        let event = sign(&keys, b.draft("42"));
        assert_eq!(event.kind.as_u16(), 9);
        assert_eq!(
            serde_json::to_value(&event.tags).unwrap(),
            serde_json::json!([
                ["h", "00000000-0000-0000-0000-000000000001"],
                ["e", "02".repeat(32), "", "reply"],
                ["p", b.recipient.to_hex()],
                ["maxplayer-reply-v1", "03".repeat(32), "1"]
            ])
        );
        let at = event.created_at;
        assert!(b.verifies(&event, "42", at, at));
        assert!(!b.verifies(&event, "42", Timestamp::from(101), Timestamp::from(99)));
        assert!(!b.verifies(&event, "42", Timestamp::from(101), Timestamp::from(102)));
        assert!(!b.verifies(&event, "42", Timestamp::from(98), Timestamp::from(99)));
    }

    #[test]
    fn rejects_wrong_author_kind_answer_id_and_signature() {
        let keys = Keys::generate();
        let b = binding(&keys);
        assert!(!accepts(&b, &sign(&Keys::generate(), b.draft("42"))));
        assert!(!accepts(&b, &sign(&keys, b.draft("42 "))));
        let mut other = b.draft("42");
        other.kind = 3403;
        assert!(!accepts(&b, &sign(&keys, other)));
        let mut changed = sign(&keys, b.draft("43"));
        changed.content = "42".into();
        assert!(!accepts(&b, &changed));
        let mut forged = sign(&keys, b.draft("42"));
        forged.sig = changed.sig;
        assert!(!accepts(&b, &forged));
    }

    #[test]
    fn rejects_even_resigned_routing_changes() {
        let keys = Keys::generate();
        let b = binding(&keys);
        let draft = b.draft("42");
        let mut swapped = draft.clone();
        swapped.tags.swap(0, 2);
        assert!(!accepts(&b, &sign(&keys, swapped)));
        for (i, j) in [(3, 0), (0, 1), (1, 1), (1, 2), (1, 3), (2, 1), (3, 1), (3, 2)] {
            let mut wrong = draft.clone();
            wrong.tags[i].0[j].push('1');
            assert!(!accepts(&b, &sign(&keys, wrong)), "tag {i} field {j}");
        }
        let mut extra = draft.clone();
        extra.tags.push(draft.tags[0].clone());
        assert!(!accepts(&b, &sign(&keys, extra)));
        let mut short = draft;
        short.tags.pop();
        assert!(!accepts(&b, &sign(&keys, short)));
    }
}
