//! Free first-turn buyer checks. No network, wallet, or authority to publish.
//! The caller authenticates the origin and membership, atomically reserves the
//! question id and rate budget, and persists admission plus exact offer before
//! dispatch. Never reconstruct the association or review from seller input.
pub mod free;
pub mod thread;
use super::{delivery, ReplyBinding};
use crate::{
    gateway::{OfferDraft, PaymentMode},
    kinds::TEAM_MESSAGE_KIND,
    private_content::{
        builders, evidence::PrivateEvidence, runtime::Policy, wire, Error, PreparedContent, Result,
    },
};
use maxplayer_private_protocol::picker;
use nostr_sdk::{Event, EventId, Keys, PublicKey, Timestamp};
use uuid::Uuid;

/// A trusted, currently authorized member/expert pair, not a relay request body.
/// Revoke by dropping the association; allocate a fresh generation on every add.
#[derive(Clone, PartialEq, Eq)]
pub struct Association {
    pub community: PublicKey,
    pub channel: Uuid,
    pub generation: EventId,
    pub member: PublicKey,
    pub seller: PublicKey,
    pub buyer: PublicKey,
    /// Unique, resolved handle without '@'. Never used in place of a key.
    pub handle: String,
    paired: bool,
}

pub struct Question {
    scope: Association,
    id: EventId,
    prompt: String,
    original: String,
    admitted: Timestamp,
}
impl Association {
    /// Build from a trusted current channel snapshot and stored link only.
    pub fn from_picker(
        access: &picker::Access<'_>,
        link: &picker::Link,
        directory: &picker::Directory<'_>,
        buyer: PublicKey,
        now: Timestamp,
    ) -> Option<Self> {
        let (seller, generation, handle) = link.resolve(access, directory, now)?;
        let channel = Uuid::parse_str(access.channel).ok()?;
        if directory
            .pairing()
            .is_some_and(|pair| pair != (buyer, seller))
        {
            return None;
        }
        if channel.to_string() != access.channel {
            return None;
        }
        Some(Self {
            community: access.community,
            channel,
            generation,
            member: access.actor,
            seller,
            buyer,
            handle: handle.to_owned(),
            paired: directory.pairing().is_some(),
        })
    }

    /// Accept the simple root-message form only. Unknown tags (including edits,
    /// quotes, reply context and display-only references) are not requests.
    pub fn admit(
        &self,
        origin: PublicKey,
        q: &Event,
        beat: &Event,
        now: Timestamp,
    ) -> Result<Question> {
        if origin != self.community {
            return Err(Error("invalid Buzz origin"));
        }
        let prompt =
            addressed_prompt(q, self.member, self.seller, self.channel, &self.handle, now)?;
        let available = if self.paired {
            picker::paired_available(beat, now, self.seller)
                && delivery::paired_seat(&crate::job_lifecycle::event_to_draft(beat))
        } else {
            beat.pubkey == self.seller
                && picker::available(beat, now)
                && delivery::advertised(&crate::job_lifecycle::event_to_draft(beat))
        };
        if !available {
            return Err(Error("unavailable Buzz seller"));
        }
        Ok(Question {
            scope: self.clone(),
            id: q.id,
            prompt: prompt.into(),
            original: serde_json::to_string(q).map_err(|_| Error("invalid Buzz question"))?,
            admitted: now,
        })
    }
}

pub(super) fn addressed_prompt<'a>(
    q: &'a Event,
    member: PublicKey,
    seller: PublicKey,
    channel_id: Uuid,
    handle: &str,
    now: Timestamp,
) -> Result<&'a str> {
    message_prompt(q, member, seller, channel_id, handle, now, None)
}

/// Accept only direct replies to an authenticated root. A root marker by
/// itself is a top-level post on mobile, not consent to continue a session.
pub(super) fn message_prompt<'a>(
    q: &'a Event,
    member: PublicKey,
    seller: PublicKey,
    channel_id: Uuid,
    handle: &str,
    now: Timestamp,
    root: Option<EventId>,
) -> Result<&'a str> {
    let mut root_marker = false;
    let mut reply_marker = false;
    let t = now.as_secs();
    if member == seller
        || q.pubkey != member
        || q.kind.as_u16() != TEAM_MESSAGE_KIND
        || q.content.len() > 4096
        || q.created_at.as_secs() < t.saturating_sub(60)
        || q.created_at.as_secs() > t.saturating_add(15)
        || handle.is_empty()
        || handle
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '@')
        || q.verify().is_err()
    {
        return Err(Error("invalid Buzz question"));
    }
    let mut channel = false;
    let mut addressed = false;
    let mut label = false;
    let mut ms = false;
    let mut client = false;
    for tag in q.tags.iter() {
        match tag.as_slice() {
            [k, v] if k == "h" && !channel && v == &channel_id.to_string() => channel = true,
            [k, v] if k == "p" && !addressed && v == &seller.to_hex() => addressed = true,
            [k, id, relay, marker]
                if k == "e"
                    && relay.is_empty()
                    && root.is_some_and(|r| r.to_hex() == *id && r != q.id) =>
            {
                match marker.as_str() {
                    "root" if !root_marker => root_marker = true,
                    "reply" if !reply_marker => reply_marker = true,
                    _ => return Err(Error("ambiguous Buzz thread")),
                }
            }
            // Stock Buzz may attach display metadata. It can never replace a p tag.
            [k, v, _] if k == "mention" && !label && v == &seller.to_hex() => label = true,
            [k, v] if k == "ms" && !ms && v.parse::<u64>().is_ok() => ms = true,
            [k, v] if k == "client-id" && !client && !v.is_empty() && v.len() <= 128 => {
                client = true
            }
            _ => return Err(Error("unexpected Buzz routing tag")),
        }
    }
    let prompt = q
        .content
        .strip_prefix('@')
        .and_then(|s| s.strip_prefix(handle))
        .map(|s| s.strip_prefix(':').unwrap_or(s))
        .and_then(|s| s.strip_prefix(char::is_whitespace))
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.split_whitespace().any(|w| w.starts_with('@')))
        .ok_or(Error("expected one explicit Buzz mention"))?;
    if !channel || !addressed || reply_marker != root.is_some() {
        return Err(Error("missing Buzz recipient"));
    }
    Ok(prompt)
}

impl Question {
    pub fn id(&self) -> EventId {
        self.id
    }

    /// Prepare once for the durable outbox, never regenerate on retry. This
    /// prepares the marketplace task only; the signed original stays inside the encrypted task. No transcript or channel data in model text.
    pub fn prepare(
        &self,
        current: &Association,
        keys: &Keys,
        policy: &Policy,
        job: &str,
        deadline: Timestamp,
    ) -> Result<builders::PreparedOffer> {
        if current != &self.scope || keys.public_key() != current.buyer || deadline <= self.admitted
        {
            return Err(Error("invalid Buzz dispatch context"));
        }
        let draft = OfferDraft::new(
            self.prompt.clone(),
            "text/markdown",
            0,
            deadline.as_secs(),
            current.seller.to_hex(),
        )
        .with_payment_mode(PaymentMode::None)
        .accepting_delivery(["inline"]);
        builders::prepare_with_question(
            keys,
            &draft,
            builders::OfferOptions {
                visibility: wire::Visibility::Private,
                category: wire::Output::Text,
                service: &policy.service,
                job_id: job,
                attachments: vec![],
                contribution: None,
            },
            &policy.host,
            Some(self.original.clone()),
        )
    }

    /// Additional gate, not a substitute for normal receipt verification,
    /// authenticated review, settlement, or the parent visibility check.
    /// Pass the stored offer id and the result id and text of a passing review.
    pub fn checked_reply(
        &self,
        current: &Association,
        offer: EventId,
        reviewed_result: EventId,
        reviewed_text: &str,
        trade: &PrivateEvidence,
        policy: &Policy,
    ) -> Result<Event> {
        if current != &self.scope
            || trade.offer.id != offer
            || trade.result.id != reviewed_result
            || trade.claim.pubkey != current.seller
        {
            return Err(Error("wrong Buzz trade"));
        }
        let o = wire::validate_private(&trade.offer, &policy.host)?;
        let r = wire::validate_private(&trade.result, &policy.host)?;
        if o.get("visibility") != Some("private")
            || o.get("discovery") != Some("targeted")
            || o.get("param:payment") != Some("none")
            || o.get("amount") != Some("0")
            || o.participants.len() != 1
            || !o.participants.contains(&current.seller.to_hex())
            || r.get("delivery") != Some("inline")
            || r.has("reply")
            || r.has("creq")
        {
            return Err(Error("not a free private initial Buzz turn"));
        }
        let verified = trade.validate(&current.buyer.to_hex(), policy)?;
        let task = PreparedContent::decode(
            trade
                .task_envelope
                .as_deref()
                .ok_or(Error("missing private Buzz task"))?,
        )?;
        if task.body().buzz_question_v1.as_deref() != Some(self.original.as_str())
            || task.body().text != self.prompt
            || !task.body().attachments.is_empty()
            || verified.answer.as_deref() != Some(reviewed_text)
        {
            return Err(Error("wrong Buzz task or reviewed answer"));
        }
        let answer = PreparedContent::decode(
            trade
                .answer_envelope
                .as_deref()
                .ok_or(Error("missing Buzz answer"))?,
        )?;
        let json = answer
            .body()
            .buzz_reply_v1
            .as_deref()
            .ok_or(Error("missing signed Buzz reply"))?;
        let reply: Event =
            serde_json::from_str(json).map_err(|_| Error("invalid signed Buzz reply"))?;
        let binding = ReplyBinding {
            channel: current.channel,
            parent: self.id,
            recipient: current.member,
            seller: current.seller,
            offer,
            turn: std::num::NonZeroU32::MIN,
        };
        let deadline = Timestamp::from(wire::decimal(o.required("param:deadline")?)?);
        if !binding.verifies(&reply, reviewed_text, self.admitted, deadline) {
            return Err(Error("wrong signed Buzz reply"));
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    mod free_tests;
    mod seller_tests;
    mod thread_tests;
    use super::*;
    use crate::{
        gateway::{self, EventDraft, TagSpec},
        heartbeat::HeartbeatDraft,
        home::{AdmissionPolicy, TargetedAdmission},
        private_content::{carriers, job_hash, ContentType},
    };
    struct Fixture {
        scope: Association,
        buyer: Keys,
        member: Keys,
        seller: Keys,
        beat: Event,
        now: Timestamp,
    }
    impl Fixture {
        fn new() -> Self {
            let buyer = Keys::generate();
            let member = Keys::generate();
            let seller = Keys::generate();
            let scope = Association {
                community: Keys::generate().public_key(),
                channel: Uuid::from_u128(1),
                generation: EventId::from_byte_array([2; 32]),
                buyer: buyer.public_key(),
                member: member.public_key(),
                seller: seller.public_key(),
                handle: "calc-lab".into(),
                paired: false,
            };
            let mut d = HeartbeatDraft::new(true, 0, 0, vec!["https://mint.example".into()])
                .with_takes_no_payment(true)
                .with_admission(AdmissionPolicy {
                    pool: false,
                    targeted: TargetedAdmission::Open,
                })
                .to_event_draft();
            delivery::advertise(&mut d).unwrap();
            let beat = builders::sign(&seller, d).unwrap();
            Self {
                scope,
                buyer,
                member,
                seller,
                now: beat.created_at,
                beat,
            }
        }
        fn draft(&self) -> EventDraft {
            EventDraft::new(
                TEAM_MESSAGE_KIND,
                vec![
                    TagSpec::new(["h", &self.scope.channel.to_string()]),
                    TagSpec::new(["p", &self.scope.seller.to_hex()]),
                ],
                "@calc-lab private question",
            )
        }
        fn sign(&self, d: EventDraft, at: u64) -> Event {
            gateway::nostr::event_builder(&d)
                .unwrap()
                .custom_created_at(Timestamp::from(at))
                .sign_with_keys(&self.member)
                .unwrap()
        }
        fn admit(&self, q: &Event) -> Result<Question> {
            self.scope
                .admit(self.scope.community, q, &self.beat, self.now)
        }
    }
    #[test]
    fn picker_link_controls_buyer_admission() {
        let f = Fixture::new();
        let profile = builders::sign(
            &f.seller,
            EventDraft::new(0, vec![], r#"{"name":"calc-lab"}"#),
        )
        .unwrap();
        let now = Timestamp::now();
        let dir = picker::Directory::new([(&profile, &f.beat)], [], now);
        let members = std::collections::BTreeSet::from([f.scope.member]);
        let room = f.scope.channel.to_string();
        let access = picker::Access {
            community: f.scope.community,
            channel: &room,
            actor: f.scope.member,
            members: &members,
            may_manage: true,
        };
        let link = picker::Link::new(access.community, &room, f.scope.seller);
        assert!(Association::from_picker(&access, &link, &dir, f.scope.buyer, now).is_none());
        let cmd = f.sign(
            EventDraft::new(picker::ADD, f.draft().tags, ""),
            now.as_secs(),
        );
        let linked = link.apply(&access, &cmd, &dir, now).unwrap();
        let auth = Association::from_picker(&access, &linked, &dir, f.scope.buyer, now).unwrap();
        assert_eq!(auth.generation, cmd.id);
        assert!(auth
            .admit(
                access.community,
                &f.sign(f.draft(), now.as_secs()),
                &f.beat,
                now
            )
            .is_ok());
    }

    #[test]
    fn only_fresh_unambiguous_originals() {
        let f = Fixture::new();
        let t = f.now.as_secs();
        for at in [t - 60, t + 15] {
            assert!(f.admit(&f.sign(f.draft(), at)).is_ok());
        }
        for at in [t - 61, t + 16] {
            assert!(f.admit(&f.sign(f.draft(), at)).is_err());
        }
        let mut mobile = f.draft();
        mobile.content = "@calc-lab: hi".into();
        mobile.tags.extend([
            TagSpec::new(["ms", "450"]),
            TagSpec::new(["client-id", "client-1"]),
            TagSpec::new(["mention", &f.scope.seller.to_hex(), "calc-lab"]),
        ]);
        assert!(f.admit(&f.sign(mobile.clone(), t)).is_ok());
        mobile.tags.remove(1);
        assert!(f.admit(&f.sign(mobile, t)).is_err());
        let mut q = f.sign(f.draft(), t);
        assert!(f.scope.admit(f.scope.member, &q, &f.beat, f.now).is_err());
        let mut beat = f.beat.clone();
        beat.content.push('!');
        assert!(f.scope.admit(f.scope.community, &q, &beat, f.now).is_err());
        q.content.push('!');
        assert!(f.admit(&q).is_err());
        for text in [
            "@calc-lab ",
            "@calc-lab2 hello",
            "> @calc-lab hi",
            "@calc-lab hi @bob",
        ] {
            let mut d = f.draft();
            d.content = text.into();
            assert!(f.admit(&f.sign(d, t)).is_err());
        }
        for tag in ["p", "mention", "e", "edit", "h"] {
            let mut d = f.draft();
            d.tags.push(TagSpec::new([tag, &f.scope.buyer.to_hex()]));
            assert!(f.admit(&f.sign(d, t)).is_err());
        }
        let mut d = f.draft();
        d.tags[1].0[1] = f.scope.buyer.to_hex();
        assert!(f.admit(&f.sign(d, t)).is_err());
    }

    #[test]
    fn free_private_trade_matches_exact_review_and_generation() {
        let f = Fixture::new();
        let s = &f.scope;
        let q = f.admit(&f.sign(f.draft(), f.now.as_secs() + 15)).unwrap();
        let policy = Policy {
            service: Keys::generate().public_key().to_hex(),
            host: wire::HostPolicy {
                git_prefix: "https://git.example/jobs/".into(),
                accepted_mints: vec!["https://mint.example".into()],
            },
        };
        let host = &policy.host;
        let deadline = Timestamp::from(f.now.as_secs() + 300);
        let job = "33".repeat(32);
        let mut removed = s.clone();
        removed.generation = EventId::from_byte_array([3; 32]);
        assert!(q
            .prepare(&removed, &f.buyer, &policy, &job, deadline)
            .is_err());
        assert!(q.prepare(s, &f.member, &policy, &job, deadline).is_err());
        let prepared = q.prepare(s, &f.buyer, &policy, &job, deadline).unwrap();
        let offer = prepared.event;
        let task = prepared.task.unwrap();
        assert_eq!(task.body().text, "private question");
        assert!(!serde_json::to_string(&offer)
            .unwrap()
            .contains("private question"));
        let id = offer.id.to_hex();
        let buyer = s.buyer.to_hex();
        let seller = s.seller.to_hex();
        let mut local = gateway::claim_draft(
            &id,
            &buyer,
            &seller,
            gateway::ClaimPayment::None,
            &["codex".into()],
            &crate::heartbeat::SeatCapability::default(),
        );
        local.tags.push(TagSpec::new(["session", "1"]));
        let claim = builders::sign(
            &f.seller,
            carriers::project(&offer, &local, None, None, host).unwrap(),
        )
        .unwrap();
        let local = gateway::award_draft(&id, &claim.id.to_hex(), &buyer, &seller);
        let award = builders::sign(
            &f.buyer,
            carriers::project(&offer, &local, None, None, host).unwrap(),
        )
        .unwrap();
        let mut body = carriers::prepare_content(
            &offer,
            Some(&claim),
            Some(&award),
            &seller,
            &policy.service,
            ContentType::Answer,
            "42".into(),
            None,
            host,
        )
        .unwrap()
        .body()
        .clone();
        let binding = ReplyBinding {
            channel: s.channel,
            parent: q.id(),
            recipient: s.member,
            seller: s.seller,
            offer: offer.id,
            turn: std::num::NonZeroU32::MIN,
        };
        let reply = builders::sign(&f.seller, binding.draft("42")).unwrap();
        body.buzz_reply_v1 = Some(serde_json::to_string(&reply).unwrap());
        let answer = PreparedContent::new(body).unwrap();
        // The receipt co-signature is checked separately by the normal settlement path.
        let local = gateway::inline_result_draft(
            &id,
            &buyer,
            "text/markdown",
            0,
            &job_hash(&id).unwrap(),
            &"11".repeat(64),
            "42",
            &[],
        );
        let result = builders::sign(
            &f.seller,
            carriers::project(&offer, &local, Some(&award), Some(&answer), host).unwrap(),
        )
        .unwrap();
        let mut trade = PrivateEvidence {
            offer,
            claim,
            award,
            result,
            task_envelope: Some(task.envelope().into()),
            answer_envelope: Some(answer.envelope().into()),
        };
        let oid = trade.offer.id;
        let rid = trade.result.id;
        thread_tests::exercise(&f, &q, &trade, &policy);
        assert_eq!(
            q.checked_reply(s, oid, rid, "42", &trade, &policy)
                .unwrap()
                .id,
            reply.id
        );
        assert!(q
            .checked_reply(&removed, oid, rid, "42", &trade, &policy)
            .is_err());
        assert!(q.checked_reply(s, oid, rid, "43", &trade, &policy).is_err());
        assert!(q.checked_reply(s, oid, oid, "42", &trade, &policy).is_err());
        trade.result.content.push('!');
        assert!(q.checked_reply(s, oid, rid, "42", &trade, &policy).is_err());
    }
    #[test]
    fn named_only_pair_hides_buyer_and_requires_the_local_pairing() {
        let f = Fixture::new();
        let root = tempfile::tempdir().unwrap();
        let mut home = crate::home::bootstrap(root.path()).unwrap();
        let buyer = f.scope.buyer;
        let key = f.scope.seller.to_hex();
        home.config.privacy.private_content_v2 = true;
        home.config.privacy.private_job_repos = true;
        home.config.privacy.private_jobs = true;
        home.config.privacy.git_base = Some("https://git.example/jobs/".into());
        home.config.privacy.service_pubkey = Some(Keys::generate().public_key().to_hex());
        home.config.seller = Some(
            serde_json::from_value(serde_json::json!({
                "rate_sats":0,"takes_no_payment":true,"git_remote":"relay-git","agents":["codex"],
                "accept_offers_only_from":[buyer.to_hex()]
            }))
            .unwrap(),
        );
        let mut draft = HeartbeatDraft::new(true, 0, 0, vec!["https://mint.example".into()])
            .with_takes_no_payment(true)
            .with_admission(AdmissionPolicy::from_seller_config(
                home.config.seller.as_ref().unwrap(),
            ))
            .to_event_draft();
        let plain = draft.clone();
        delivery::advertise_pair(&mut draft, &home, &key);
        assert_eq!(draft.tags, plain.tags);
        home.config.privacy.buzz_buyer_pubkey = Some(buyer.to_hex());
        home.config.privacy.buzz_handle = Some(f.scope.handle.clone());
        delivery::advertise_pair(&mut draft, &home, &buyer.to_hex());
        assert_eq!(draft.tags, plain.tags);
        home.config.privacy.private_jobs = false;
        delivery::advertise_pair(&mut draft, &home, &key);
        assert_eq!(draft.tags, plain.tags);
        home.config.privacy.private_jobs = true;
        delivery::advertise_pair(&mut draft, &home, &key);
        let beat = builders::sign(&f.seller, draft).unwrap();
        assert!(!serde_json::to_string(&beat)
            .unwrap()
            .contains(&buyer.to_hex()));
        let profile = builders::sign(
            &f.seller,
            EventDraft::new(0, vec![], r#"{"name":"calc-lab"}"#),
        )
        .unwrap();
        let now = Timestamp::now();
        let dir = picker::Directory::paired([(&profile, &beat)], [], now, buyer, f.scope.seller);
        let room = f.scope.channel.to_string();
        let members = std::collections::BTreeSet::from([f.scope.member]);
        let access = picker::Access {
            community: f.scope.community,
            channel: &room,
            actor: f.scope.member,
            members: &members,
            may_manage: true,
        };
        let cmd = f.sign(
            EventDraft::new(picker::ADD, f.draft().tags, ""),
            now.as_secs(),
        );
        let linked = picker::Link::new(access.community, &room, f.scope.seller)
            .apply(&access, &cmd, &dir, now)
            .unwrap();
        assert!(Association::from_picker(&access, &linked, &dir, f.scope.member, now).is_none());
        let scope = Association::from_picker(&access, &linked, &dir, buyer, now).unwrap();
        let q = f.sign(f.draft(), now.as_secs());
        assert!(scope.admit(access.community, &q, &beat, now).is_ok());
        assert!(scope.admit(access.community, &q, &f.beat, now).is_err());
        assert!(f.scope.admit(access.community, &q, &beat, now).is_err());
        home.config
            .seller
            .as_mut()
            .unwrap()
            .accept_offers_only_from
            .push(f.scope.member.to_hex());
        let mut changed = plain.clone();
        delivery::advertise_pair(&mut changed, &home, &key);
        assert_eq!(changed.tags, plain.tags);
    }
}
