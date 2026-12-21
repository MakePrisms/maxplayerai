//! Offline contract, not an alternate way to authorize production work.
//! Real kind-9 signatures, routing and SQLite; authorities, seat and relay are fixtures.
use super::*;
use rusqlite::Connection;
mod access;
mod execution;
mod ledger;
#[cfg(feature = "acp")]
mod permission;
mod signup;

const CAP: u32 = 3;
const ROOM: &str = "cb981fa2-a6db-4970-a9a0-9d5c5528c61b";

struct Lab {
    db: Connection,
    stream: Stream,
    community: &'static str,
    seller: Keys,
    buyer: Keys,
    access: access::Access,
    seat: execution::Seat,
}

// Supplied by a trusted observation fixture, never inferred from the forwarded event.
struct Observation {
    community: &'static str,
    id: EventId,
    now: u64,
}
// The worker receives a scoped workspace and input only, never signer or relay credentials.
struct Admitted<'a> {
    scope: String,
    input: &'a str,
    turn: u32,
}
struct Pending {
    turn: u32,
    source: String,
    reply: Event,
}
impl Lab {
    fn new() -> Self {
        Self::with_seller(Keys::generate())
    }
    fn with_seller(seller: Keys) -> Self {
        let buyer = Keys::generate();
        let community = "test.buzz";
        let stream = Stream::new(seller.public_key(), ROOM.parse().unwrap(), "astra").unwrap();
        let access = access::fixture(
            buyer.public_key(),
            stream.agent,
            community,
            stream.channel,
            u64::MAX,
        );
        let db = Connection::open_in_memory().unwrap();
        ledger::init(&db).unwrap();
        Self {
            db,
            seller,
            buyer,
            community,
            stream,
            access,
            seat: execution::fixture(),
        }
    }
    fn mention(&self, text: &str, thread: Option<(EventId, EventId)>) -> Event {
        let mut tags = vec![
            Tag::parse(["p", &self.stream.agent.to_hex()]).unwrap(),
            Tag::parse(["h", ROOM]).unwrap(),
        ];
        if let Some((root, parent)) = thread {
            tags.push(Tag::parse(["e", &root.to_hex(), "", "root"]).unwrap());
            tags.push(Tag::parse(["e", &parent.to_hex(), "", "reply"]).unwrap());
        }
        EventBuilder::new(Kind::from(9u16), format!("@astra {text}"))
            .tags(tags)
            .sign_with_keys(&self.buyer)
            .unwrap()
    }
    fn observed(&self, e: &Event) -> Observation {
        Observation {
            community: self.community,
            id: e.id,
            now: e.created_at.as_secs(),
        }
    }
    // Review callback models an independently verified PASS bound to the exact event.
    fn prepare(
        &mut self,
        e: &Event,
        obs: Observation,
        pass: impl FnMut(&Event) -> Option<EventId>,
    ) -> Option<Pending> {
        self.prepare_with_refresh(e, obs, pass, |_| {})
    }
    fn prepare_with_refresh(
        &mut self,
        e: &Event,
        obs: Observation,
        mut pass: impl FnMut(&Event) -> Option<EventId>,
        refresh: impl FnOnce(&mut access::Access),
    ) -> Option<Pending> {
        use futures_util::FutureExt;
        self.prepare_async(e, obs, |event| std::future::ready(pass(&event)), refresh)
            .now_or_never()
            .expect("synchronous verdict fixture")
    }
    async fn prepare_async<F: std::future::Future<Output = Option<EventId>>>(
        &mut self,
        e: &Event,
        obs: Observation,
        mut pass: impl FnMut(Event) -> F,
        refresh: impl FnOnce(&mut access::Access),
    ) -> Option<Pending> {
        let q = self.stream.question(e)?;
        let eligible = |access: &access::Access| {
            access.permits(e.pubkey, q.agent, obs.community, q.channel, obs.now)
        };
        if obs.community != self.community
            || obs.id != e.id
            || obs.now.checked_sub(e.created_at.as_secs())? > 120
            || !eligible(&self.access)
        {
            return None;
        }
        let mut previous = None;
        let mut targets = 0;
        for tag in e.tags.iter() {
            let t = tag.as_slice();
            match t.first()?.as_str() {
                "p" => {
                    if t.len() != 2 {
                        return None;
                    }
                    targets += 1;
                }
                "h" if t.len() != 2 => return None,
                "e" => match t.get(3)?.as_str() {
                    "reply" => previous = Some(EventId::from_hex(t.get(1)?).ok()?.to_hex()),
                    "root" => {}
                    _ => return None,
                },
                "mention" => return None,
                _ => {}
            }
        }
        let valid = |event: &Event| {
            crate::review::team::Request::message(event.clone())
                .ok()?
                .validate(&q.agent)
                .ok()?;
            Some(())
        };
        if targets != 1 || valid(e).is_none() || pass(e.clone()).await? != e.id {
            return None;
        }
        let scope = serde_json::to_string(&(
            self.community,
            q.channel.to_string(),
            q.root.to_hex(),
            e.pubkey.to_hex(),
            q.agent.to_hex(),
        ))
        .ok()?;
        let source = q.source.to_hex();
        let turn = ledger::reserve(&mut self.db, &source, &scope, previous.as_deref(), CAP)?;
        // A failure after reservation holds the turn. No automatic retry or hook fallback.
        let job = Admitted {
            scope,
            input: q.prompt(),
            turn,
        };
        let result = self.seat.run(&job.scope, job.input)?;
        let reply = q.reply(&self.seller, &result)?;
        valid(&reply)?;
        if pass(reply.clone()).await? != reply.id {
            return None;
        }
        refresh(&mut self.access);
        if !eligible(&self.access) || !ledger::stage(&self.db, &source, &reply.id.to_hex()) {
            return None;
        }
        Some(Pending {
            turn: job.turn,
            source,
            reply,
        })
    }
    fn run(&mut self, e: &Event) -> Option<Pending> {
        self.prepare(e, self.observed(e), |event| Some(event.id))
    }
    fn ack(&self, p: &Pending) -> bool {
        ledger::ack(&self.db, &p.source, &p.reply.id.to_hex())
    }
}

#[test]
fn three_signed_turns_no_buyer_daemon_or_fabricated_award() {
    let mut lab = Lab::new();
    let first = lab.mention("write alpha", None);
    let mut e = first.clone();
    for (n, (input, output)) in [
        ("write alpha", "saved"),
        ("append beta", "updated"),
        ("read", "alphabeta"),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(e.content, format!("@astra {input}"));
        let p = lab.run(&e).unwrap();
        assert_eq!(p.turn, n as u32 + 1);
        assert_eq!(p.reply.content, output);
        p.reply.verify().unwrap();
        assert_eq!(p.reply.pubkey, lab.seller.public_key());
        assert_eq!(p.reply.kind, Kind::from(9u16));
        assert_ne!(e.pubkey, p.reply.pubkey);
        assert!(lab.run(&e).is_none());
        let next = lab.mention(
            if n == 0 { "append beta" } else { "read" },
            Some((first.id, p.reply.id)),
        );
        assert!(lab.run(&next).is_none());
        assert!(lab.ack(&p));
        e = next;
    }
    assert!(lab.run(&e).is_none());
}
#[test]
fn reject_wrong_origin_stale_replay_ambiguous_or_tampered() {
    let mut lab = Lab::new();
    let mut e = lab.mention("read", None);
    let mut obs = lab.observed(&e);
    obs.community = "other.buzz";
    assert!(lab.prepare(&e, obs, |_| panic!()).is_none());
    let mut obs = lab.observed(&e);
    obs.now += 121;
    assert!(lab.prepare(&e, obs, |_| panic!()).is_none());
    let mut tags = e.tags.iter().cloned().collect::<Vec<_>>();
    tags.push(Tag::parse(["p", &Keys::generate().public_key().to_hex()]).unwrap());
    let ambiguous = EventBuilder::new(e.kind, &e.content)
        .tags(tags)
        .sign_with_keys(&lab.buyer)
        .unwrap();
    assert!(lab.run(&ambiguous).is_none());
    e.content.push('!');
    assert!(lab.run(&e).is_none());
}
#[test]
fn fail_closed_on_missing_or_unrelated_verdict_or_revocation() {
    let mut lab = Lab::new();
    let e = lab.mention("write alpha", None);
    assert!(lab.prepare(&e, lab.observed(&e), |_| None).is_none());
    assert!(lab.prepare(&e, lab.observed(&e), |_| Some(e.id)).is_none());
    assert!(lab.run(&e).is_none());
    lab.access.revoke();
    let fresh = lab.mention("read", None);
    assert!(lab
        .prepare(&fresh, lab.observed(&fresh), |_| panic!())
        .is_none());
}
#[test]
fn no_foreign_parent_or_new_execution_when_draining() {
    let mut lab = Lab::new();
    let e = lab.mention("read", None);
    let p = lab.run(&e).unwrap();
    assert!(lab.ack(&p));
    assert!(lab.run(&lab.mention("read", Some((e.id, e.id)))).is_none());
    lab.seat.drain();
    assert!(lab
        .run(&lab.mention("read", Some((e.id, p.reply.id))))
        .is_none());
}

#[test]
fn separately_linked_buyer_cannot_resume_another_workspace() {
    let mut lab = Lab::new();
    let first = lab.mention("write alpha", None);
    let result = lab.run(&first).unwrap();
    assert!(lab.ack(&result));
    lab.buyer = Keys::generate();
    let copied = lab.mention("read", Some((first.id, result.reply.id)));
    assert!(lab.run(&copied).is_none());
    lab.access = access::fixture(
        lab.buyer.public_key(),
        lab.stream.agent,
        lab.community,
        lab.stream.channel,
        u64::MAX,
    );
    assert!(lab.run(&copied).is_none());
    let fresh = lab.mention("read", None);
    assert_eq!(lab.run(&fresh).unwrap().reply.content, "empty");
}

#[test]
fn revoked_after_execution_holds_reply_and_future_events_are_not_admitted() {
    let mut lab = Lab::new();
    let e = lab.mention("write alpha", None);
    let mut early = lab.observed(&e);
    early.now -= 1;
    assert!(lab.prepare(&e, early, |_| panic!()).is_none());
    let mut reviewed = Vec::new();
    let outcome = lab.prepare_with_refresh(
        &e,
        lab.observed(&e),
        |event| {
            reviewed.push(event.pubkey);
            Some(event.id)
        },
        access::Access::revoke,
    );
    assert_eq!(reviewed, [lab.buyer.public_key(), lab.seller.public_key()]);
    assert!(outcome.is_none());
}

#[test]
fn duplicate_thread_or_stream_rejected_before_screening() {
    let mut lab = Lab::new();
    let first = lab.mention("read", None);
    let reply = lab.run(&first).unwrap();
    assert!(lab.ack(&reply));
    let e = lab.mention("read", Some((first.id, reply.reply.id)));
    for extra in [
        Tag::parse(["h", "b563ee33-9097-463d-929b-ce2b1745abcb"]).unwrap(),
        Tag::parse(["e", &"12".repeat(32), "", "reply"]).unwrap(),
        Tag::parse(["e", &"12".repeat(32), "", "root"]).unwrap(),
    ] {
        let forged = EventBuilder::new(e.kind, e.content.clone())
            .tag(extra)
            .tags(e.tags.iter().cloned())
            .sign_with_keys(&lab.buyer)
            .unwrap();
        assert!(lab
            .prepare(&forged, lab.observed(&forged), |_| panic!())
            .is_none());
    }
}

/// Called by the real local reviewer worker fixture (classifier responses scripted).
#[cfg(feature = "acp")]
pub(crate) async fn exercise_screening<F: std::future::Future<Output = Result<(), String>>>(
    seller: Keys,
    mut review: impl FnMut(Event) -> F,
) {
    let mut lab = Lab::with_seller(seller);
    let mut verdicts = Vec::new();
    for (i, text) in ["write alpha", "append beta", "read"]
        .into_iter()
        .enumerate()
    {
        let e = lab.mention(text, None);
        let mut seen = Vec::new();
        let pending = lab
            .prepare_async(
                &e,
                lab.observed(&e),
                |event| {
                    seen.push(event.pubkey);
                    let id = event.id;
                    let result = review(event);
                    async move { result.await.ok().map(|_| id) }
                },
                |_| {},
            )
            .await;
        assert_eq!(seen[0], lab.buyer.public_key());
        if i == 0 {
            assert_eq!(seen.len(), 1);
        } else {
            assert_eq!(seen, [lab.buyer.public_key(), lab.seller.public_key()]);
        }
        verdicts.push(pending.is_some());
        if let Some(p) = pending {
            assert!(lab.ack(&p));
        }
    }
    assert_eq!(verdicts, [false, false, true]);
}
