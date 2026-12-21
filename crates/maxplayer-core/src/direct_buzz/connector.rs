//! Offline contract, not an alternate way to authorize production work.
//! Real kind-9 signatures, routing and SQLite; authorities, seat and relay are fixtures.
use super::*;
use crate::seller_node::run::connector_slots::Lease;
use rusqlite::Connection;
use std::{cell::RefCell, sync::Arc};
fn now() -> u64 {
    nostr_sdk::prelude::Timestamp::now().as_secs()
}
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
    _dir: tempfile::TempDir,
    generation: Arc<()>,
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
    scope: String,
    staged: u64,
    generation: Arc<()>,
    lease: RefCell<Option<Lease>>,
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
        let dir = tempfile::tempdir().unwrap();
        let db = Connection::open(dir.path().join("turns.sqlite")).unwrap();
        ledger::init(&db).unwrap();
        Self {
            db,
            _dir: dir,
            generation: Arc::new(()),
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
            now: now(),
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
        let eligible = |access: &access::Access, time| {
            access.permits(e.pubkey, q.agent, obs.community, q.channel, time)
        };
        if obs.community != self.community
            || obs.id != e.id
            || obs.now.checked_sub(e.created_at.as_secs())? > 120
            || !eligible(&self.access, obs.now)
        {
            return None;
        }
        let mut rooted = false;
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
                "e" if t.len() != 4 || !t[2].is_empty() => return None,
                "e" => match t.get(3)?.as_str() {
                    "reply" if previous.is_none() => {
                        previous = Some(EventId::from_hex(t.get(1)?).ok()?.to_hex())
                    }
                    "root" if !rooted => rooted = true,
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
        if targets != 1 || rooted != previous.is_some() || valid(e).is_none() {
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
        let duplicate: bool = self
            .db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM buzz_connector_turns WHERE event_id = ?1)",
                [&source],
                |r| r.get(0),
            )
            .ok()?;
        if duplicate || pass(e.clone()).await? != e.id {
            return None;
        }
        let lease = self.seat.enter()?;
        let start = now();
        if start.checked_sub(e.created_at.as_secs())? > 120 || !eligible(&self.access, start) {
            return None;
        }
        // With our only permit held, no other delivery can still be in flight.
        // Reclaim dropped/uncertain and expired workspaces, never their replay IDs.
        for old in self.seat.scopes() {
            if !ledger::resumable(&self.db, &old, start)? {
                self.seat.purge(&old);
            }
        }
        if previous.is_none() && self.seat.scopes().len() >= 2 {
            return None;
        }
        let turn = ledger::reserve(
            &mut self.db,
            &source,
            &scope,
            previous.as_deref(),
            CAP,
            start,
        )?;
        let job = Admitted {
            scope,
            input: q.prompt(),
            turn,
        };
        // From here on every failure holds the turn, never falling back to the hook.
        let prepared = async {
            let result = self.seat.execute(&lease, &job.scope, job.input, job.turn)?;
            let reply = q.reply(&self.seller, &result)?;
            valid(&reply)?;
            if pass(reply.clone()).await? != reply.id {
                return None;
            }
            refresh(&mut self.access);
            let staged = now();
            if staged.checked_sub(start)? > 300
                || !eligible(&self.access, staged)
                || !ledger::stage(&self.db, &source, &reply.id.to_hex())
            {
                return None;
            }
            Some((reply, staged))
        }
        .await;
        let Some((reply, staged)) = prepared else {
            self.seat.purge(&job.scope);
            return None;
        };
        Some(Pending {
            turn: job.turn,
            source,
            reply,
            scope: job.scope,
            staged,
            generation: self.generation.clone(),
            lease: RefCell::new(Some(lease)),
        })
    }
    fn run(&mut self, e: &Event) -> Option<Pending> {
        self.prepare(e, self.observed(e), |event| Some(event.id))
    }
    fn ack(&mut self, p: &Pending) -> bool {
        self.finish(p, Some(p.reply.id), now())
    }

    // An exact positive ACK is usable once, only within this operation and generation.
    fn finish(&mut self, p: &Pending, accepted: Option<EventId>, at: u64) -> bool {
        if !Arc::ptr_eq(&self.generation, &p.generation) {
            return false;
        }
        let Some(_lease) = p.lease.borrow_mut().take() else {
            return false;
        };
        let ok = accepted == Some(p.reply.id)
            && at.checked_sub(p.staged).is_some_and(|age| age <= 30)
            && ledger::ack(&self.db, &p.source, &p.reply.id.to_hex(), at);
        if !ok || p.turn == CAP {
            self.seat.purge(&p.scope);
        }
        ok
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
    assert_eq!(
        lab.db
            .query_row(
                "SELECT count(*) FROM connector_history WHERE job=?1 AND buyer=?2 AND seller=?3
         AND source='buzz' AND delivery='seller-reported'",
                [
                    first.id.to_hex(),
                    lab.buyer.public_key().to_hex(),
                    lab.seller.public_key().to_hex()
                ],
                |r| r.get::<_, u32>(0)
            )
            .unwrap(),
        3
    );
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
    assert!(
        lab.prepare(&fresh, lab.observed(&fresh), |_| panic!())
            .is_none()
    );
}
#[test]
fn no_foreign_parent_or_new_execution_when_draining() {
    let mut lab = Lab::new();
    let e = lab.mention("read", None);
    let p = lab.run(&e).unwrap();
    assert!(lab.ack(&p));
    assert!(lab.run(&lab.mention("read", Some((e.id, e.id)))).is_none());
    lab.seat.drain();
    assert!(
        lab.run(&lab.mention("read", Some((e.id, p.reply.id))))
            .is_none()
    );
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
    early.now = e.created_at.as_secs() - 1;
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
        assert!(
            lab.prepare(&forged, lab.observed(&forged), |_| panic!())
                .is_none()
        );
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
    let mut thread = None;
    for (i, text) in ["read", "append beta", "write alpha", "append beta", "read"]
        .into_iter()
        .enumerate()
    {
        let e = lab.mention(text, thread);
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
            assert_eq!(p.turn as usize, i - 1);
            assert_eq!(p.reply.content, ["saved", "updated", "alphabeta"][i - 2]);
            assert!(lab.ack(&p));
            thread = Some((thread.map_or(e.id, |(root, _)| root), p.reply.id));
        }
    }
    assert_eq!(verdicts, [false, false, true, true, true]);
}

#[test]
fn native_claim_and_connector_share_a_gate_through_ack() {
    let mut lab = Lab::new();
    assert!(lab.seat.slots.claim("normal"));
    let first = lab.mention("write alpha", None);
    assert!(lab.run(&first).is_none());
    lab.seat.slots.release("normal");
    let p = lab.run(&first).unwrap();
    assert!(!lab.seat.slots.claim("next"));
    assert_eq!(lab.seat.slots.running(), 1);
    lab.seat.drain();
    assert!(lab.ack(&p));
    assert!(!lab.ack(&p));
    assert_eq!(lab.seat.slots.running(), 0);
    assert!(lab.seat.slots.claim("next"));
    lab.seat.slots.release("next");
    assert!(lab.run(&lab.mention("read", None)).is_none());
}

#[test]
fn interrupted_refused_foreign_and_late_ack_cannot_advance() {
    for case in 0..4 {
        let mut lab = Lab::new();
        let first = lab.mention("write alpha", None);
        let p = lab.run(&first).unwrap();
        let next = lab.mention("read", Some((first.id, p.reply.id)));
        match case {
            0 => {
                lab.db = Connection::open(lab._dir.path().join("turns.sqlite")).unwrap();
                lab.generation = Arc::new(());
                lab.seat = execution::fixture();
            }
            1 => assert!(!lab.finish(&p, None, p.staged)),
            2 => assert!(!lab.finish(&p, Some(first.id), p.staged)),
            _ => assert!(!lab.finish(&p, Some(p.reply.id), p.staged + 31)),
        }
        assert!(!lab.ack(&p));
        assert!(lab.run(&first).is_none());
        assert!(lab.run(&next).is_none());
        assert_eq!(lab.seat.slots.running(), 0);
        assert_eq!(
            lab.db
                .query_row("SELECT delivery FROM connector_history", [], |r| r
                    .get::<_, String>(0))
                .unwrap(),
            "held"
        );
    }
}

#[test]
fn expired_or_lost_workspace_cannot_resume() {
    for missing in [false, true] {
        let mut lab = Lab::new();
        let first = lab.mention("write alpha", None);
        let p = lab.run(&first).unwrap();
        assert!(lab.ack(&p));
        if missing {
            lab.seat.purge(&p.scope);
        } else {
            lab.db
                .execute(
                    "UPDATE buzz_connector_turns SET delivered_at=?1",
                    [now() - 900],
                )
                .unwrap();
        }
        let next = lab.mention("append beta", Some((first.id, p.reply.id)));
        assert!(lab.run(&next).is_none());
        assert!(lab.run(&next).is_none());
    }
}

#[test]
fn parent_only_does_not_create_a_new_job() {
    let mut lab = Lab::new();
    let first = lab.mention("write alpha", None);
    let p = lab.run(&first).unwrap();
    assert!(lab.ack(&p));
    let next = lab.mention("append beta", Some((first.id, p.reply.id)));
    let ambiguous = EventBuilder::new(next.kind, &next.content)
        .tags(
            next.tags
                .iter()
                .filter(|t| t.as_slice().get(3).map(String::as_str) != Some("root"))
                .cloned(),
        )
        .sign_with_keys(&lab.buyer)
        .unwrap();
    assert!(
        lab.prepare(&ambiguous, lab.observed(&ambiguous), |_| panic!())
            .is_none()
    );
}

pub(crate) fn exercise_capacity(
    seller: Keys,
    slots: crate::seller_node::run::connector_slots::Slots,
    drain: crate::seller_node::shutdown::DrainSignal,
    inspect: impl Fn(bool),
) {
    let mut lab = Lab::with_seller(seller);
    lab.seat.slots = slots;
    lab.seat.drain = drain;
    let e = lab.mention("write alpha", None);
    assert!(lab.run(&e).is_none());
    inspect(false);
    let pending = lab.run(&e).unwrap();
    inspect(true);
    assert!(lab.ack(&pending));
    assert!(lab.run(&lab.mention("read", None)).is_none());
}

#[test]
fn bounded_workspace_pool_reclaims_idle_and_abandoned_without_replay() {
    let mut lab = Lab::new();
    let a = lab.mention("write alpha", None);
    let b = lab.mention("read", None);
    let c = lab.mention("append beta", None);
    for e in [&a, &b] {
        let p = lab.run(e).unwrap();
        assert!(lab.ack(&p));
    }
    assert!(lab.run(&c).is_none());
    lab.db
        .execute(
            "UPDATE buzz_connector_turns SET delivered_at=?1 WHERE event_id=?2",
            rusqlite::params![now() - 900, a.id.to_hex()],
        )
        .unwrap();
    drop(lab.run(&c).unwrap());
    assert!(lab.run(&c).is_none());
    let d = lab.mention("write alpha", None);
    let d = EventBuilder::new(d.kind, &d.content)
        .tags(d.tags.iter().cloned())
        .tag(Tag::parse(["-"]).unwrap())
        .sign_with_keys(&lab.buyer)
        .unwrap();
    assert!(lab.run(&d).is_some());
    assert_eq!(lab.seat.scopes().len(), 2);
    assert!(lab.run(&a).is_none());
}

#[test]
fn orphaned_workspaces_are_purged_without_blocking_new_signed_work() {
    let mut lab = Lab::new();
    let first = lab.mention("write alpha", None);
    let p = lab.run(&first).unwrap();
    assert!(lab.ack(&p));
    // Simulate an orphan without removing the original replay record.
    lab.db
        .execute(
            "UPDATE buzz_connector_turns SET scope='other' WHERE event_id=?1",
            [first.id.to_hex()],
        )
        .unwrap();
    let next = lab.mention("read", None);
    let fresh = lab.run(&next).unwrap();
    assert_eq!(lab.seat.scopes(), [fresh.scope.clone()]);
    assert!(lab.ack(&fresh));
    assert!(lab.run(&first).is_none());
}
