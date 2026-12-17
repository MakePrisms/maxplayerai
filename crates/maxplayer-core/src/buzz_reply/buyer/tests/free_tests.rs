use super::*;
use crate::buzz_reply::buyer::free::{Admission, FreeBuyer};

fn policy() -> Policy {
    Policy {
        service: Keys::generate().public_key().to_hex(),
        host: wire::HostPolicy {
            git_prefix: "https://git.example/jobs/".into(),
            accepted_mints: vec!["https://mint.example".into()],
        },
    }
}
fn request(f: &Fixture, idx: u64) -> Event {
    let mut d = f.draft();
    d.content.push_str(&idx.to_string());
    f.sign(d, f.now.as_secs())
}
fn submit(db: &mut FreeBuyer, f: &Fixture, q: &Event, p: &Policy) -> Result<Admission> {
    db.admit(&f.scope, f.scope.community, q, &f.beat, f.now, &f.buyer, p)
}

#[test]
fn restart_reuses_exact_offer_stop_and_removal_block_handoff() {
    let f = Fixture::new();
    let p = policy();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("free.db");
    let mut db = FreeBuyer::open(&path).unwrap();
    let q = request(&f, 0);
    assert!(submit(&mut db, &f, &q, &p).is_err());
    db.set_enabled(true).unwrap();
    let Admission::Queued(offer) = submit(&mut db, &f, &q, &p).unwrap() else {
        panic!("missing new offer")
    };
    assert_eq!(db.pending(f.now).unwrap(), vec![q.id]);
    let mut original = None;
    let scope = &f.scope;
    let mut second = FreeBuyer::open(&path).unwrap();
    let attempt = db.handoff(
        scope,
        scope.community,
        &q,
        &f.beat,
        f.now,
        &p,
        |question, prepared| {
            assert_eq!(question.id(), q.id);
            assert!(second.pending(f.now)?.is_empty());
            assert!(second
                .handoff(
                    scope,
                    scope.community,
                    &q,
                    &f.beat,
                    f.now,
                    &p,
                    |_, _| panic!("racing handoff")
                )
                .is_err());
            // The control writer must succeed while the sink is still running.
            second.set_enabled(false)?;
            second.set_enabled(true)?;
            let mut tags = wire::validate_private(&prepared.event, &p.host)?;
            assert!(free::only_seller(&tags, scope.seller));
            assert!(!free::only_seller(&tags, scope.member));
            tags.participants.insert(scope.member.to_hex());
            assert!(!free::only_seller(&tags, scope.seller));
            assert_eq!(prepared.event.id, offer);
            assert!(!prepared.event.content.contains("private question"));
            assert_eq!(
                wire::validate_private(&prepared.event, &p.host)?.get("param:payment"),
                Some("none")
            );
            original = Some((
                serde_json::to_string(&prepared.event).unwrap(),
                prepared.task.unwrap().envelope().to_owned(),
            ));
            Err(Error("simulated local handoff failure"))
        },
    );
    assert!(attempt.is_err());
    assert!(original.is_some());
    drop(db);
    let mut db = FreeBuyer::open(&path).unwrap();
    assert_eq!(submit(&mut db, &f, &q, &p).unwrap(), Admission::Duplicate);
    let mut control = FreeBuyer::open(&path).unwrap();
    control.set_enabled(false).unwrap();
    assert!(db
        .handoff(
            scope,
            scope.community,
            &q,
            &f.beat,
            f.now,
            &p,
            |_, _| panic!("paused")
        )
        .is_err());
    control.set_enabled(true).unwrap();
    let mut revoked = scope.clone();
    revoked.generation = q.id;
    assert!(db
        .handoff(
            &revoked,
            scope.community,
            &q,
            &f.beat,
            f.now,
            &p,
            |_, _| panic!("revoked")
        )
        .is_err());
    db.handoff(
        scope,
        scope.community,
        &q,
        &f.beat,
        f.now,
        &p,
        |_, prepared| {
            assert!(
                original
                    == Some((
                        serde_json::to_string(&prepared.event).unwrap(),
                        prepared.task.unwrap().envelope().to_owned()
                    ))
            );
            Ok(())
        },
    )
    .unwrap();
    assert!(db.pending(f.now).unwrap().is_empty());
    assert_eq!(submit(&mut db, &f, &q, &p).unwrap(), Admission::Duplicate);
    assert!(db
        .handoff(
            scope,
            scope.community,
            &q,
            &f.beat,
            f.now,
            &p,
            |_, _| panic!("duplicate")
        )
        .is_err());
}

#[test]
fn rolling_user_and_channel_limits_survive_reopen() {
    let mut f = Fixture::new();
    let p = policy();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("free.db");
    let mut db = FreeBuyer::open(&path).unwrap();
    db.set_enabled(true).unwrap();
    let start = f.now;
    for _ in 0..4 {
        f.member = Keys::generate();
        f.scope.member = f.member.public_key();
        for i in 0..5 {
            assert!(matches!(
                submit(&mut db, &f, &request(&f, i), &p),
                Ok(Admission::Queued(_))
            ));
        }
        assert_eq!(
            submit(&mut db, &f, &request(&f, 0), &p).unwrap(),
            Admission::Duplicate
        );
        assert_eq!(
            submit(&mut db, &f, &request(&f, 5), &p),
            Err(Error("Buzz request limit reached"))
        );
    }
    drop(db);
    let mut db = FreeBuyer::open(&path).unwrap();
    f.member = Keys::generate();
    f.scope.member = f.member.public_key();
    f.now = Timestamp::from(start.as_secs() + 59);
    assert_eq!(
        submit(&mut db, &f, &request(&f, 6), &p),
        Err(Error("Buzz request limit reached"))
    );
    f.now = Timestamp::from(start.as_secs() + 60);
    assert!(matches!(
        submit(&mut db, &f, &request(&f, 7), &p),
        Ok(Admission::Queued(_))
    ));
}

#[test]
fn concurrent_last_slot_has_one_winner() {
    let f = Fixture::new();
    let p = policy();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("free.db");
    let mut one = FreeBuyer::open(&path).unwrap();
    one.set_enabled(true).unwrap();
    let two = FreeBuyer::open(&path).unwrap();
    for i in 0..4 {
        submit(&mut one, &f, &request(&f, i), &p).unwrap();
    }
    let barrier = std::sync::Barrier::new(2);
    let run = |mut db: FreeBuyer, i| {
        let q = request(&f, i);
        barrier.wait();
        submit(&mut db, &f, &q, &p)
    };
    let (a, b) = std::thread::scope(|s| {
        let a = s.spawn(|| run(one, 4));
        let b = run(two, 5);
        (a.join().unwrap(), b)
    });
    assert_eq!(
        [a, b]
            .iter()
            .filter(|r| matches!(r, Ok(Admission::Queued(_))))
            .count(),
        1
    );
    assert_eq!(
        FreeBuyer::open(&path)
            .unwrap()
            .pending(f.now)
            .unwrap()
            .len(),
        5
    );
}

#[test]
fn buzz_session_reserves_startup_margin_without_bypassing_dedup() {
    let f = Fixture::new();
    let p = policy();
    let dir = tempfile::tempdir().unwrap();
    let mut db = FreeBuyer::open(&dir.path().join("session.db")).unwrap();
    db.set_enabled(true).unwrap();
    let s = &f.scope;
    let q = request(&f, 10);
    db.admit_session(s, s.community, &q, &f.beat, f.now, &f.buyer, &p).unwrap();
    assert!(matches!(submit(&mut db, &f, &q, &p).unwrap(), Admission::Duplicate));
    db.handoff(s, s.community, &q, &f.beat, f.now, &p, |_, job| {
        let tags = wire::validate_private(&job.event, &p.host)?;
        let end = wire::decimal(tags.required("param:deadline")?)?;
        assert_eq!(end, f.now.as_secs()+900);
        assert!(crate::session::turn_can_start(f.now.as_secs()+60, end, crate::home::DEFAULT_SESSION_WRAP_UP_SECS));
        crate::buzz_reply::route::binding(&job.event,job.task.as_ref().unwrap(),&p,&s.seller.to_hex(),
            Some(&(s.buyer.to_hex(),s.handle.clone())),f.now.as_secs())?;
        Ok(())
    }).unwrap();
}
