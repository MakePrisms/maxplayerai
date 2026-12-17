//! Free private answers. Only an explicitly configured, named-only seat may
//! advertise the paired mode. That mode never exposes buyer keys in a tag.
use super::ReplyBinding;
use crate::gateway::{EventDraft, TagSpec};
use crate::home::TargetedAdmission;
use crate::private_content::{
    store::ContentStore, ContentBody, ContentType, Error, PreparedContent, Result,
    MAX_INLINE_ANSWER_BYTES,
};
use crate::seller_node::signer::SignerHandle;
use nostr_sdk::{Event, Timestamp};

const TAG: &str = "buzz-reply-v1";

fn eligible(beat: &EventDraft) -> bool {
    crate::heartbeat::parse_heartbeat(beat).is_ok_and(|seat| {
        seat.accepting
            && seat.takes_no_payment
            && seat.rate_sats == 0
            && seat
                .admission
                .is_some_and(|a| a.targeted == TargetedAdmission::Open)
    })
}

/// Call on a fresh local draft only after enabling the complete private path.
pub fn advertise(beat: &mut EventDraft) -> Result<()> {
    if !eligible(beat) || beat.tags.iter().any(|t| t.first() == Some(TAG)) {
        return Err(Error("ineligible Buzz heartbeat"));
    }
    beat.tags.push(TagSpec::new([TAG, "y"]));
    Ok(())
}

/// Discovery hint only. Caller must verify the signed, latest, fresh heartbeat,
/// private-job support and all payment terms independently at dispatch.
pub fn advertised(beat: &EventDraft) -> bool {
    let mut tags = beat.tags.iter().filter(|t| t.first() == Some(TAG));
    eligible(beat) && tags.next() == Some(&TagSpec::new([TAG, "y"])) && tags.next().is_none()
}

pub(super) fn paired_seat(beat: &EventDraft) -> bool {
    crate::heartbeat::parse_heartbeat(beat).is_ok_and(|s| {
        s.accepting
            && s.takes_no_payment
            && s.rate_sats == 0
            && s.admission
                .is_some_and(|a| !a.pool && a.targeted == TargetedAdmission::Named)
    })
}

/// The configured handle must exactly match the published kind-0 display_name
/// (or name when display_name is absent). A rename requires re-pairing.
pub(crate) fn advertise_pair(
    beat: &mut EventDraft,
    home: &crate::home::MaxplayerHome,
    seller: &str,
) {
    let cfg = &home.config.privacy;
    let (Some(buyer), Some(handle), Some(seat)) = (
        &cfg.buzz_buyer_pubkey,
        &cfg.buzz_handle,
        &home.config.seller,
    ) else {
        return;
    };
    if buyer == seller
        || seat.accept_offers_only_from.as_slice() != std::slice::from_ref(buyer)
        || !crate::home::buyer_pubkey_is_reachable(buyer)
        || handle.is_empty()
        || handle.len() > 64
        || !handle
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        || crate::private_content::runtime::Policy::from_home(home).is_err()
        || !paired_seat(beat)
        || beat.tags.iter().any(|t| t.first() == Some(TAG))
    {
        return;
    }
    beat.tags.push(TagSpec::new([TAG, "paired"]));
}

impl ReplyBinding {
    /// For a negotiated turn only. Supply a fresh private answer body from
    /// carriers::prepare_content after validating selection, and the persisted
    /// signing second within the authorized turn. Never take these from model output.
    /// Run on the delivery worker, not the heartbeat loop (local SQLite I/O).
    /// Use the returned commitment for the receipt and the existing private outbox
    /// for encrypted copies; never publish this nested event on a public relay.
    pub async fn prepare_private_answer(
        &self,
        signer: &SignerHandle,
        store: &mut ContentStore,
        body: ContentBody,
        at: Timestamp,
    ) -> Result<PreparedContent> {
        // First-turn receipts and the seller outbox MUST share one intent.
        // A concurrent ordinary result wins or conflicts; it cannot be replaced.
        let intent = if self.turn.get() == 1 {
            format!("answer:{}", self.offer.to_hex())
        } else {
            format!("buzz-reply-v1:{}:{}", self.offer.to_hex(), self.turn)
        };
        self.prepare_keyed(signer, store, body, at, intent).await
    }

    pub(super) async fn prepare_keyed(
        &self,
        signer: &SignerHandle,
        store: &mut ContentStore,
        mut body: ContentBody,
        at: Timestamp,
        intent: String,
    ) -> Result<PreparedContent> {
        body.validate()?;
        if signer.public_key_hex() != self.seller.to_hex()
            || body.author != signer.public_key_hex()
            || body.offer_id.as_deref() != Some(self.offer.to_hex().as_str())
            || body.kind != ContentType::Answer
            || body.buzz_reply_v1.is_some()
            || !body.attachments.is_empty()
            || body.revision != 0
            || body.text.trim().is_empty()
            || body.text.len() > MAX_INLINE_ANSWER_BYTES
        {
            return Err(Error("invalid private Buzz answer context"));
        }
        let json = if let Some(old) = store.saved_intent(&intent)? {
            old.body()
                .buzz_reply_v1
                .clone()
                .ok_or(Error("missing saved Buzz reply"))?
        } else {
            let time =
                i64::try_from(at.as_secs()).map_err(|_| Error("invalid Buzz signing time"))?;
            signer
                .sign(self.draft(&body.text), time)
                .await
                .map_err(|_| Error("Buzz signer unavailable"))?
                .map_err(|_| Error("Buzz signing failed"))?
                .json
        };
        let reply: Event = serde_json::from_str(&json).map_err(|_| Error("invalid Buzz event"))?;
        if !self.verifies(&reply, &body.text, at, at) {
            return Err(Error("Buzz reply binding mismatch"));
        }
        body.buzz_reply_v1 = Some(json);
        // prepare_once checks the entire intent except the randomized message id.
        store.prepare_once(&intent, body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        heartbeat::HeartbeatDraft,
        home::{bootstrap, AdmissionPolicy},
        private_content::{transport::unwrap_content, BODY_SCHEMA},
        seller_node::signer,
    };
    use nostr_sdk::{EventId, Keys, PublicKey};

    #[test]
    fn only_opted_in_open_free_seats() {
        let make = |free, rate, targeted| {
            HeartbeatDraft::new(true, 0, rate, vec!["https://mint.example".into()])
                .with_takes_no_payment(free)
                .with_admission(AdmissionPolicy {
                    pool: false,
                    targeted,
                })
                .to_event_draft()
        };
        let mut beat = make(true, 0, TargetedAdmission::Open);
        assert!(!advertised(&beat));
        advertise(&mut beat).unwrap();
        assert!(advertised(&beat));
        assert!(advertise(&mut beat).is_err());
        beat.tags.push(TagSpec::new([TAG, "n"]));
        assert!(!advertised(&beat));
        for mut b in [
            make(false, 0, TargetedAdmission::Open),
            make(true, 1, TargetedAdmission::Open),
            make(true, 0, TargetedAdmission::Closed),
        ] {
            assert!(advertise(&mut b).is_err());
        }
    }

    #[tokio::test]
    async fn committed_signed_answer_survives_restart_and_private_wrap() {
        let root = tempfile::tempdir().unwrap();
        let home = bootstrap(root.path()).unwrap();
        let signer = signer::spawn(&home).unwrap();
        let buyer = Keys::generate();
        let seller = PublicKey::from_hex(signer.public_key_hex()).unwrap();
        let mut recipients = vec![
            seller.to_hex(),
            buyer.public_key().to_hex(),
            Keys::generate().public_key().to_hex(),
        ];
        recipients.sort();
        let mut b = ReplyBinding {
            seller,
            recipient: Keys::generate().public_key(),
            channel: uuid::Uuid::from_u128(1),
            parent: EventId::from_byte_array([2; 32]),
            offer: EventId::from_byte_array([3; 32]),
            turn: std::num::NonZeroU32::MIN,
        };
        let mut body = ContentBody {
            schema: BODY_SCHEMA.into(),
            job_id: "10".repeat(32),
            offer_id: Some(b.offer.to_hex()),
            award_id: Some("11".repeat(32)),
            message_id: "12".repeat(32),
            kind: ContentType::Answer,
            revision: 0,
            supersedes: None,
            author: seller.to_hex(),
            recipients,
            text: "secret answer".into(),
            buzz_reply_v1: None,
            buzz_question_v1: None,
            requested_output: None,
            dispatch: None,
            attachments: vec![],
            contribution: None,
        };
        assert!(!serde_json::to_string(&body)
            .unwrap()
            .contains("buzz_reply_v1"));
        let path = root.path().join("test.sqlite");
        let mut db = ContentStore::open(&path).unwrap();
        let at = Timestamp::now();
        let first = b
            .prepare_private_answer(&signer, &mut db, body.clone(), at)
            .await
            .unwrap();
        drop(db);
        let mut db = ContentStore::open(&path).unwrap();
        body.message_id = "13".repeat(32);
        let retry = b
            .prepare_private_answer(&signer, &mut db, body.clone(), at)
            .await
            .unwrap();
        assert!(first.envelope() == retry.envelope());
        assert!(signer
            .wrap_private_content(retry.clone(), Keys::generate().public_key().to_hex())
            .await
            .unwrap()
            .is_err());
        let wrap = signer
            .wrap_private_content(retry, buyer.public_key().to_hex())
            .await
            .unwrap()
            .unwrap();
        let wire = serde_json::to_string(&wrap).unwrap();
        assert!(!wire.contains("secret answer") && !wire.contains(&b.parent.to_hex()));
        assert!(unwrap_content(&Keys::generate(), &wrap).await.is_err());
        let got = unwrap_content(&buyer, &wrap).await.unwrap();
        assert_eq!(first.commitment(), got.commitment());
        let reply: Event =
            serde_json::from_str(got.body().buzz_reply_v1.as_ref().unwrap()).unwrap();
        assert!(b.verifies(&reply, "secret answer", at, at));
        let mut altered = got.body().clone();
        altered.text.push('!');
        assert!(PreparedContent::new(altered).is_err());
        for s in [" ".into(), "é".repeat(2049), "changed".into()] {
            let mut wrong = body.clone();
            wrong.text = s;
            assert!(b
                .prepare_private_answer(&signer, &mut db, wrong, at)
                .await
                .is_err());
        }
        b.parent = EventId::from_byte_array([4; 32]);
        assert!(b
            .prepare_private_answer(&signer, &mut db, body.clone(), at)
            .await
            .is_err());
        b.seller = buyer.public_key();
        assert!(b
            .prepare_private_answer(&signer, &mut db, body, at)
            .await
            .is_err());
    }
}
