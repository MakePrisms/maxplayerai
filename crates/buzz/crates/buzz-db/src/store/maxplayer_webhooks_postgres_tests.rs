//! MAXPLAYER: PostgreSQL contract for outgoing agent webhooks: registrations, the
//! coalescing outbox, claims, outcomes and the circuit breaker. The community-deletion
//! fence and purge are covered in
//! `deletion::postgres_tests::maxplayer_webhooks_are_fenced_and_purged`.
use crate::maxplayer_webhooks::{
    ClaimedDelivery, DeliveryAdmission, DeliveryOutcome, Expect, HeaderSet, NewDelivery, PresetSet,
    SetOutcome, TeamsChange, WebhookChange, WebhookSet, BREAKER_FAILURES, MAX_QUEUED_PER_WEBHOOK,
};
use crate::{Db, DbConfig};
use buzz_core::CommunityId;
use chrono::{DurationRound as _, TimeDelta, Utc};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

async fn connect() -> Db {
    let db = Db::new(&DbConfig {
        database_url: crate::test_support::database_url(),
        max_connections: 5,
        min_connections: 0,
        ..DbConfig::default()
    })
    .await
    .expect("connect to isolated database");
    if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
        db.migrate().await.expect("migrate test DB");
    }
    db
}

async fn create_community(pool: &PgPool) -> CommunityId {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("webhooks-{}.example", id.simple()))
        .execute(pool)
        .await
        .expect("create community");
    CommunityId::from_uuid(id)
}

/// An open relay: no membership, owner or allowlist requirement.
const OPEN: DeliveryAdmission = DeliveryAdmission {
    require_membership: false,
    allow_owner_membership: false,
    require_allowlist: false,
};

fn events() -> Vec<String> {
    vec!["team.message".into(), "team.member_joined".into()]
}

async fn register(db: &Db, community: CommunityId, pubkey: &[u8], url: &str) -> i64 {
    let events = events();
    db.maxplayer_set_webhook(
        community,
        pubkey,
        WebhookSet {
            url,
            events: &events,
            secret_enc: Some("sealed-1"),
            fallback_secret_enc: None,
            keep_events: false,
        },
    )
    .await
    .expect("set webhook")
    .0
    .generation
}

fn ping(pubkey: &[u8], generation: i64, event: &str, team: Uuid, message: &str) -> NewDelivery {
    let id = format!(
        "evt_{}",
        Uuid::new_v4().simple().to_string()[..26].to_uppercase()
    )
    .replace(['I', 'L', 'O', 'U'], "0");
    NewDelivery {
        id: id.clone(),
        pubkey: pubkey.to_vec(),
        name: "default".to_owned(),
        generation,
        event: event.to_owned(),
        team: Some(team),
        payload: json!({
            "id": id,
            "event": event,
            "team": team.to_string(),
            "message_id": message,
            "actor": { "pubkey": format!("author-of-{message}") },
            "created_at": message.len(),
        }),
        due_at: Utc::now() - TimeDelta::seconds(1),
    }
}

async fn rows(
    pool: &PgPool,
    community: CommunityId,
) -> Vec<(String, String, i32, serde_json::Value)> {
    sqlx::query_as(
        "SELECT event, state, attempts, payload FROM maxplayer_webhook_outbox \
         WHERE community_id = $1 ORDER BY created_at, id",
    )
    .bind(community.as_uuid())
    .fetch_all(pool)
    .await
    .expect("read outbox")
}

async fn claim(db: &Db, community: CommunityId) -> Vec<ClaimedDelivery> {
    db.maxplayer_claim_webhook_deliveries(community, 16, Utc::now() + TimeDelta::seconds(30), OPEN)
        .await
        .expect("claim")
}

/// set → set (keeps the secret, bumps the generation) → rotate with grace → set with a
/// new secret (drops the grace secret) → delete (also drops queued deliveries).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn registration_lifecycle() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [7u8; 32];
    assert!(db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        register(&db, community, &agent, "https://a.example/h").await,
        1
    );

    let only_messages = vec!["team.message".to_owned()];
    let (kept, _) = db
        .maxplayer_set_webhook(
            community,
            &agent,
            WebhookSet {
                url: "https://b.example/h",
                events: &only_messages,
                secret_enc: None,
                fallback_secret_enc: Some("unused-fallback"),
                keep_events: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        kept.secret_enc, "sealed-1",
        "an update without a secret keeps it, ignoring the fallback"
    );
    assert_eq!(kept.url, "https://b.example/h");
    assert_eq!(kept.events, only_messages);
    assert_eq!(kept.generation, 2);

    let until = Utc::now() + TimeDelta::minutes(15);
    assert!(db
        .maxplayer_rotate_webhook_secret(community, &agent, "sealed-2", Some(until))
        .await
        .unwrap());
    let rotated = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rotated.secret_enc, "sealed-2");
    assert_eq!(rotated.prev_secret_enc.as_deref(), Some("sealed-1"));
    assert!(rotated.prev_secret_until.is_some());

    let (replaced, _) = db
        .maxplayer_set_webhook(
            community,
            &agent,
            WebhookSet {
                url: "https://b.example/h",
                events: &only_messages,
                secret_enc: Some("sealed-3"),
                fallback_secret_enc: None,
                keep_events: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(replaced.secret_enc, "sealed-3");
    assert_eq!(
        replaced.prev_secret_enc, None,
        "a new secret ends the grace window"
    );

    assert!(db
        .maxplayer_rotate_webhook_secret(community, &agent, "sealed-4", None)
        .await
        .unwrap());
    let immediate = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        immediate.prev_secret_enc, None,
        "no grace keeps no old secret"
    );

    let team = Uuid::new_v4();
    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[ping(
            &agent,
            replaced.generation,
            "team.message",
            team,
            "m1",
        )],
    )
    .await
    .unwrap();
    assert!(db
        .maxplayer_delete_webhook(community, &agent)
        .await
        .unwrap());
    assert!(db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .is_none());
    assert!(rows(db.pool(), community).await.is_empty());
    assert!(!db
        .maxplayer_delete_webhook(community, &agent)
        .await
        .unwrap());
    assert!(!db
        .maxplayer_rotate_webhook_secret(community, &agent, "x", None)
        .await
        .unwrap());
}

/// Only enabled registrations subscribed to the event, among the candidates, in this
/// community.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn recipients_are_enabled_subscribed_candidates() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let other = create_community(db.pool()).await;
    let (a, b, c, d) = ([1u8; 32], [2u8; 32], [3u8; 32], [4u8; 32]);
    register(&db, community, &a, "https://a.example").await;
    let only_joins = vec!["team.member_joined".to_owned()];
    db.maxplayer_set_webhook(
        community,
        &b,
        WebhookSet {
            url: "https://b.example",
            events: &only_joins,
            secret_enc: Some("s"),
            fallback_secret_enc: None,
            keep_events: false,
        },
    )
    .await
    .unwrap();
    register(&db, community, &c, "https://c.example").await;
    sqlx::query("UPDATE maxplayer_agent_webhooks SET enabled = FALSE WHERE pubkey = $1")
        .bind(c.as_slice())
        .execute(db.pool())
        .await
        .unwrap();
    register(&db, other, &d, "https://d.example").await;

    let candidates = vec![a.to_vec(), b.to_vec(), c.to_vec(), d.to_vec()];
    let messages = db
        .maxplayer_webhook_recipients(community, &candidates, "team.message", None, OPEN)
        .await
        .unwrap();
    assert_eq!(
        messages
            .iter()
            .map(|r| r.pubkey.clone())
            .collect::<Vec<_>>(),
        vec![a.to_vec()]
    );
    let joins = db
        .maxplayer_webhook_recipients(community, &candidates, "team.member_joined", None, OPEN)
        .await
        .unwrap();
    assert_eq!(
        joins.iter().map(|r| r.pubkey.clone()).collect::<Vec<_>>(),
        vec![a.to_vec(), b.to_vec()]
    );

    // A job event belongs to no team, so a team filter does not hide it; the subscription does.
    let set = "UPDATE maxplayer_agent_webhooks SET teams = $1, events = $2 \
               WHERE community_id = $3 AND pubkey = $4";
    for (subscribed, heard) in [("team.message", vec![]), ("job.failed", vec![a.to_vec()])] {
        sqlx::query(set)
            .bind(vec![Uuid::new_v4()])
            .bind(vec![subscribed.to_owned()])
            .bind(community.as_uuid())
            .bind(a.as_slice())
            .execute(db.pool())
            .await
            .unwrap();
        for (event, want) in [("job.failed", heard), ("team.message", vec![])] {
            let got = db
                .maxplayer_webhook_recipients(community, &candidates, event, None, OPEN)
                .await
                .unwrap();
            let got: Vec<_> = got.into_iter().map(|r| r.pubkey).collect();
            assert_eq!(got, want, "{subscribed} registration, {event}");
        }
    }
    assert!(db
        .maxplayer_webhook_recipients(community, &[], "team.message", None, OPEN)
        .await
        .unwrap()
        .is_empty());
}

/// A burst of team messages folds into one unattempted ping per (agent, team) carrying the
/// newest message id; joins never fold; once a ping is claimed the next message queues anew.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn message_pings_coalesce_until_claimed() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [5u8; 32];
    let generation = register(&db, community, &agent, "https://a.example").await;
    let (team, other_team) = (Uuid::new_v4(), Uuid::new_v4());
    for (t, m) in [(team, "m1"), (team, "m2"), (team, "m3"), (other_team, "x1")] {
        db.maxplayer_enqueue_webhook_deliveries(
            community,
            &[ping(&agent, generation, "team.message", t, m)],
        )
        .await
        .unwrap();
    }
    for _ in 0..2 {
        db.maxplayer_enqueue_webhook_deliveries(
            community,
            &[ping(&agent, generation, "team.member_joined", team, "")],
        )
        .await
        .unwrap();
    }
    let queued = rows(db.pool(), community).await;
    assert_eq!(queued.len(), 4, "{queued:?}");
    let folded = queued
        .iter()
        .find(|(e, _, _, p)| e == "team.message" && p["team"] == team.to_string())
        .unwrap();
    assert_eq!(folded.3["message_id"], "m3");
    assert_eq!(folded.3["coalesced"], 3);
    assert_eq!(
        folded.3["actor"]["pubkey"], "author-of-m3",
        "the fold names the newest message's author"
    );
    assert_eq!(
        queued
            .iter()
            .filter(|(e, ..)| e == "team.member_joined")
            .count(),
        2
    );

    let claimed = claim(&db, community).await;
    assert_eq!(claimed.len(), 4);
    assert!(claimed
        .iter()
        .all(|c| c.attempt == 1 && c.url == "https://a.example"));
    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[ping(&agent, generation, "team.message", team, "m4")],
    )
    .await
    .unwrap();
    assert_eq!(
        rows(db.pool(), community).await.len(),
        5,
        "a claimed ping is never extended"
    );
}

/// Claims honour due times and leases; a generation change or a disabled registration fails
/// the old queue instead of sending it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn claims_respect_due_time_lease_and_generation() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [6u8; 32];
    let generation = register(&db, community, &agent, "https://a.example").await;
    let team = Uuid::new_v4();
    let mut later = ping(&agent, generation, "team.member_joined", team, "");
    later.due_at = Utc::now() + TimeDelta::minutes(5);
    db.maxplayer_enqueue_webhook_deliveries(community, &[later])
        .await
        .unwrap();
    assert!(claim(&db, community).await.is_empty(), "not due yet");

    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[ping(&agent, generation, "team.member_joined", team, "")],
    )
    .await
    .unwrap();
    assert_eq!(
        db.maxplayer_due_webhook_communities(None).await.unwrap(),
        vec![community]
    );
    let first = claim(&db, community).await;
    assert_eq!(first.len(), 1);
    assert!(
        claim(&db, community).await.is_empty(),
        "a leased row is not claimed twice"
    );

    // Re-registering bumps the generation: what was queued for the old one is dropped.
    register(&db, community, &agent, "https://new.example").await;
    sqlx::query(
        "UPDATE maxplayer_webhook_outbox SET next_attempt_at = now() WHERE community_id = $1",
    )
    .bind(community.as_uuid())
    .execute(db.pool())
    .await
    .unwrap();
    assert!(claim(&db, community).await.is_empty());
    let states: Vec<String> = rows(db.pool(), community)
        .await
        .into_iter()
        .map(|(_, s, ..)| s)
        .collect();
    assert_eq!(
        states.iter().filter(|s| *s == "failed").count(),
        1,
        "{states:?}"
    );
    // The row already in flight under the old registration keeps its lease.
    assert_eq!(
        states.iter().filter(|s| *s == "sending").count(),
        1,
        "{states:?}"
    );
}

/// Outcomes update the row and the registration's health: success resets it, a deferral
/// does not count the attempt, and twenty failures disable it only once they span 24 hours.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn outcomes_health_and_breaker() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [8u8; 32];
    let generation = register(&db, community, &agent, "https://a.example").await;
    let team = Uuid::new_v4();
    let enqueue_and_claim = || async {
        db.maxplayer_enqueue_webhook_deliveries(
            community,
            &[ping(&agent, generation, "team.member_joined", team, "")],
        )
        .await
        .unwrap();
        let mut c = claim(&db, community).await;
        assert_eq!(c.len(), 1);
        c.remove(0)
    };

    let d = enqueue_and_claim().await;
    let at = Utc::now() + TimeDelta::seconds(2);
    db.maxplayer_finish_webhook_delivery(&d, &DeliveryOutcome::Deferred { at })
        .await
        .unwrap();
    let (_, state, attempts, _) = rows(db.pool(), community).await.pop().unwrap();
    assert_eq!(
        (state.as_str(), attempts),
        ("pending", 0),
        "a deferral is not an attempt"
    );
    let health = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(health.consecutive_failures, 0);
    sqlx::query("DELETE FROM maxplayer_webhook_outbox WHERE community_id = $1")
        .bind(community.as_uuid())
        .execute(db.pool())
        .await
        .unwrap();

    for _ in 0..(BREAKER_FAILURES - 1) {
        let d = enqueue_and_claim().await;
        let disabled = db
            .maxplayer_finish_webhook_delivery(
                &d,
                &DeliveryOutcome::Failed {
                    status: Some(500),
                    error: "HTTP 500".into(),
                },
            )
            .await
            .unwrap();
        assert!(!disabled);
    }
    let health = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(health.consecutive_failures, BREAKER_FAILURES - 1);
    assert_eq!(health.last_status, Some(500));
    assert_eq!(health.last_error.as_deref(), Some("HTTP 500"));

    // The 20th failure within 24 hours does not open the breaker.
    let d = enqueue_and_claim().await;
    let fail = DeliveryOutcome::Failed {
        status: None,
        error: "connection failed".into(),
    };
    assert!(!db
        .maxplayer_finish_webhook_delivery(&d, &fail)
        .await
        .unwrap());
    assert!(
        db.maxplayer_get_webhook(community, &agent)
            .await
            .unwrap()
            .unwrap()
            .enabled
    );

    // Once the streak spans 24 hours, the next failure does.
    sqlx::query(
        "UPDATE maxplayer_agent_webhooks SET first_failure_at = now() - interval '25 hours' \
         WHERE community_id = $1",
    )
    .bind(community.as_uuid())
    .execute(db.pool())
    .await
    .unwrap();
    let d = enqueue_and_claim().await;
    assert!(db
        .maxplayer_finish_webhook_delivery(&d, &fail)
        .await
        .unwrap());
    let open = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert!(!open.enabled);
    assert!(open.disabled_at.is_some());
    assert!(db
        .maxplayer_webhook_recipients(community, &[agent.to_vec()], "team.member_joined", None, OPEN)
        .await
        .unwrap()
        .is_empty());

    // Setting it again closes the breaker and clears the streak; a success resets health.
    let generation = register(&db, community, &agent, "https://a.example").await;
    let reset = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert!(reset.enabled && reset.disabled_at.is_none() && reset.consecutive_failures == 0);
    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[ping(&agent, generation, "team.member_joined", team, "")],
    )
    .await
    .unwrap();
    let d = claim(&db, community).await.remove(0);
    let retry_at = Utc::now() + TimeDelta::seconds(5);
    db.maxplayer_finish_webhook_delivery(
        &d,
        &DeliveryOutcome::Retry {
            status: Some(503),
            error: "HTTP 503".into(),
            at: retry_at,
        },
    )
    .await
    .unwrap();
    assert!(
        claim(&db, community).await.is_empty(),
        "a retry waits for its time"
    );
    sqlx::query("UPDATE maxplayer_webhook_outbox SET next_attempt_at = now() WHERE state = 'pending' AND community_id = $1")
        .bind(community.as_uuid())
        .execute(db.pool())
        .await
        .unwrap();
    let d = claim(&db, community).await.remove(0);
    assert_eq!(d.attempt, 2, "the retry is the second attempt");
    db.maxplayer_finish_webhook_delivery(&d, &DeliveryOutcome::Delivered { status: 204 })
        .await
        .unwrap();
    let ok = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((ok.consecutive_failures, ok.last_status), (0, Some(204)));
    assert!(ok.last_error.is_none());
}

async fn set_with(
    db: &Db,
    community: CommunityId,
    agent: &[u8],
    secret_enc: Option<&str>,
    fallback_secret_enc: Option<&str>,
) -> (crate::maxplayer_webhooks::WebhookRecord, bool) {
    let events = events();
    db.maxplayer_set_webhook(
        community,
        agent,
        WebhookSet {
            url: "https://a.example",
            events: &events,
            secret_enc,
            fallback_secret_enc,
            keep_events: false,
        },
    )
    .await
    .expect("set webhook")
}

/// Create-or-update is one statement: a set that creates reports it and stores the
/// fallback secret; one that updates keeps the stored secret; a set after a delete
/// creates again instead of failing. (Advisor M5: the read-then-write returned a 500
/// on a racing delete and could hand out a secret that was overwritten.)
#[tokio::test]
#[ignore = "requires Postgres"]
async fn set_creates_or_updates_in_one_statement() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [9u8; 32];
    let (record, created) = set_with(&db, community, &agent, None, Some("gen-1")).await;
    assert!(created);
    assert_eq!(record.secret_enc, "gen-1");
    let (record, created) = set_with(&db, community, &agent, None, Some("gen-2")).await;
    assert!(!created, "an existing registration is updated");
    assert_eq!(
        record.secret_enc, "gen-1",
        "a fallback never replaces a secret"
    );
    let (record, created) = set_with(&db, community, &agent, Some("explicit"), Some("gen-3")).await;
    assert!(!created);
    assert_eq!(record.secret_enc, "explicit");
    assert!(db
        .maxplayer_delete_webhook(community, &agent)
        .await
        .unwrap());
    let (record, created) = set_with(&db, community, &agent, None, Some("gen-4")).await;
    assert!(
        created,
        "a set racing a delete creates a fresh registration"
    );
    assert_eq!(record.secret_enc, "gen-4");
    assert_eq!(record.generation, 1);
}

/// A rate-limit deferral returns a claimed team.message row to pending while a newer
/// ping for the same (agent, team) is already queued. Both stay; the deferred row does
/// not reopen for folding, so the next message folds into the newer one. (Advisor H1:
/// the deferral broke the coalesce index with 23505 and stranded the row.)
#[tokio::test]
#[ignore = "requires Postgres"]
async fn deferring_a_claimed_ping_keeps_a_newer_one_queued() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [10u8; 32];
    let generation = register(&db, community, &agent, "https://a.example").await;
    let team = Uuid::new_v4();
    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[ping(&agent, generation, "team.message", team, "m1")],
    )
    .await
    .unwrap();
    let claimed = claim(&db, community).await;
    assert_eq!(claimed.len(), 1);
    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[ping(&agent, generation, "team.message", team, "m2")],
    )
    .await
    .unwrap();
    db.maxplayer_finish_webhook_delivery(
        &claimed[0],
        &DeliveryOutcome::Deferred {
            at: Utc::now() + TimeDelta::seconds(2),
        },
    )
    .await
    .expect("a deferral next to a newer queued ping must not violate the coalesce index");
    let queued = rows(db.pool(), community).await;
    assert_eq!(
        queued
            .iter()
            .map(|(_, s, a, p)| (s.as_str(), *a, p["message_id"].as_str().unwrap()))
            .collect::<Vec<_>>(),
        vec![("pending", 0, "m1"), ("pending", 0, "m2")],
        "the deferral gives the attempt back and keeps both rows"
    );
    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[ping(&agent, generation, "team.message", team, "m3")],
    )
    .await
    .unwrap();
    let queued = rows(db.pool(), community).await;
    assert_eq!(queued.len(), 2, "{queued:?}");
    assert_eq!(
        queued[0].3["message_id"], "m1",
        "the deferred row is not extended"
    );
    assert_eq!(queued[1].3["message_id"], "m3");
    assert_eq!(queued[1].3["coalesced"], 2);
}

/// An outcome for a delivery queued under an older registration does not touch the
/// replaced registration's health, and a row of an older generation is never claimed.
/// (Advisor M2.)
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_stale_generation_outcome_leaves_the_new_registration_alone() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [11u8; 32];
    let generation = register(&db, community, &agent, "https://old.example").await;
    let team = Uuid::new_v4();
    for _ in 0..3 {
        db.maxplayer_enqueue_webhook_deliveries(
            community,
            &[ping(&agent, generation, "team.member_joined", team, "")],
        )
        .await
        .unwrap();
    }
    let in_flight = claim(&db, community).await;
    assert_eq!(in_flight.len(), 3);
    assert!(in_flight.iter().all(|d| d.generation == generation));
    register(&db, community, &agent, "https://new.example").await;
    db.maxplayer_finish_webhook_delivery(
        &in_flight[0],
        &DeliveryOutcome::Failed {
            status: None,
            error: "request timed out".into(),
        },
    )
    .await
    .unwrap();
    db.maxplayer_finish_webhook_delivery(
        &in_flight[1],
        &DeliveryOutcome::Retry {
            status: Some(503),
            error: "HTTP 503".into(),
            at: Utc::now(),
        },
    )
    .await
    .unwrap();
    db.maxplayer_finish_webhook_delivery(
        &in_flight[2],
        &DeliveryOutcome::Delivered { status: 200 },
    )
    .await
    .unwrap();
    let health = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(health.url, "https://new.example");
    assert_eq!(
        (
            health.consecutive_failures,
            health.last_error,
            health.last_status
        ),
        (0, None, None),
        "the old URL's answers are not the new one's health"
    );
    assert!(
        claim(&db, community).await.is_empty(),
        "the retried old-generation row is failed, not claimed"
    );
}

/// A failed attempt that will be retried shows in the health but does not count toward
/// the breaker; only a delivery that failed for good does. (Advisor L5: the spec counts
/// failed deliveries, and five attempts per delivery tripped it four times too early.)
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_final_failures_count_toward_the_breaker() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [12u8; 32];
    let generation = register(&db, community, &agent, "https://a.example").await;
    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[ping(
            &agent,
            generation,
            "team.member_joined",
            Uuid::new_v4(),
            "",
        )],
    )
    .await
    .unwrap();
    let d = claim(&db, community).await.remove(0);
    db.maxplayer_finish_webhook_delivery(
        &d,
        &DeliveryOutcome::Retry {
            status: Some(503),
            error: "HTTP 503".into(),
            at: Utc::now(),
        },
    )
    .await
    .unwrap();
    let health = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(health.consecutive_failures, 0);
    assert_eq!(health.last_status, Some(503));
    assert_eq!(health.last_error.as_deref(), Some("HTTP 503"));
    let d = claim(&db, community).await.remove(0);
    db.maxplayer_finish_webhook_delivery(
        &d,
        &DeliveryOutcome::Failed {
            status: Some(503),
            error: "HTTP 503".into(),
        },
    )
    .await
    .unwrap();
    let health = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(health.consecutive_failures, 1);
}

/// A banned agent, an agent whose owner is banned and, on a members-only relay, an
/// agent that is no longer a member get no new pings, and what was queued for them is
/// failed at claim time instead of sent. (Advisor H3.)
#[tokio::test]
#[ignore = "requires Postgres"]
async fn banned_and_removed_agents_get_no_pings() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let pool = db.pool();
    let (member, banned, owned, owner, gone) =
        ([21u8; 32], [22u8; 32], [23u8; 32], [24u8; 32], [25u8; 32]);
    let mut generations = Vec::new();
    for agent in [member, banned, owned, gone] {
        generations.push(register(&db, community, &agent, "https://a.example").await);
    }
    for key in [member, banned, owned, owner] {
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) \
             VALUES ($1, encode($2, 'hex'), 'member')",
        )
        .bind(community.as_uuid())
        .bind(key.as_slice())
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO users (community_id, pubkey, agent_owner_pubkey) VALUES ($1, $2, $3)")
        .bind(community.as_uuid())
        .bind(owned.as_slice())
        .bind(owner.as_slice())
        .execute(pool)
        .await
        .unwrap();
    let team = Uuid::new_v4();
    // Queued while everyone was admitted.
    let queued: Vec<NewDelivery> = [member, banned, owned, gone]
        .iter()
        .zip(&generations)
        .map(|(agent, g)| ping(agent, *g, "team.member_joined", team, ""))
        .collect();
    db.maxplayer_enqueue_webhook_deliveries(community, &queued)
        .await
        .unwrap();
    for key in [banned, owner] {
        sqlx::query(
            "INSERT INTO community_bans (community_id, pubkey, banned, actor_pubkey) \
             VALUES ($1, $2, true, $2)",
        )
        .bind(community.as_uuid())
        .bind(key.as_slice())
        .execute(pool)
        .await
        .unwrap();
    }
    let closed = DeliveryAdmission {
        require_membership: true,
        ..OPEN
    };
    let candidates = vec![
        member.to_vec(),
        banned.to_vec(),
        owned.to_vec(),
        gone.to_vec(),
    ];
    let db_ref = &db;
    let to = |admission| {
        let candidates = candidates.clone();
        async move {
            db_ref
                .maxplayer_webhook_recipients(
                    community,
                    &candidates,
                    "team.member_joined",
                    None,
                    admission,
                )
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.pubkey)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        to(OPEN).await,
        vec![member.to_vec(), gone.to_vec()],
        "bans apply on an open relay too, also through the owner"
    );
    assert_eq!(
        to(closed).await,
        vec![member.to_vec()],
        "a members-only relay also drops a non-member"
    );
    let claimed = db
        .maxplayer_claim_webhook_deliveries(
            community,
            16,
            Utc::now() + TimeDelta::seconds(30),
            closed,
        )
        .await
        .unwrap();
    assert_eq!(
        claimed.iter().map(|d| d.pubkey.clone()).collect::<Vec<_>>(),
        vec![member.to_vec()]
    );
    let failed = rows(pool, community)
        .await
        .into_iter()
        .filter(|(_, s, ..)| s == "failed")
        .count();
    assert_eq!(failed, 3, "the others' queued pings are failed, not sent");
}

/// Discovery and pruning read the table and skip a community being deleted; pruning
/// goes in batches; an agent's queue is capped, but a fold is always taken. (Advisor M1:
/// pruning only knew communities seen since the process started.)
#[tokio::test]
#[ignore = "requires Postgres"]
async fn pruning_discovery_and_the_queue_cap() {
    let db = connect().await;
    let pool = db.pool();
    let community = create_community(pool).await;
    let fenced = create_community(pool).await;
    let agent = [13u8; 32];
    let generation = register(&db, community, &agent, "https://a.example").await;
    let fenced_generation = register(&db, fenced, &agent, "https://a.example").await;
    let team = Uuid::new_v4();
    db.maxplayer_enqueue_webhook_deliveries(
        fenced,
        &[ping(
            &agent,
            fenced_generation,
            "team.member_joined",
            team,
            "",
        )],
    )
    .await
    .unwrap();
    sqlx::query("UPDATE communities SET deletion_state = 'fenced' WHERE id = $1")
        .bind(fenced.as_uuid())
        .execute(pool)
        .await
        .unwrap();
    assert!(
        !db.maxplayer_due_webhook_communities(None)
            .await
            .unwrap()
            .contains(&fenced),
        "a community being deleted is not polled"
    );

    // Old finished rows are found from the table alone and pruned.
    let old: Vec<NewDelivery> = (0..3)
        .map(|_| ping(&agent, generation, "team.member_joined", team, ""))
        .collect();
    db.maxplayer_enqueue_webhook_deliveries(community, &old)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE maxplayer_webhook_outbox SET state = 'done', created_at = now() - interval '25 hours' \
         WHERE community_id = $1",
    )
    .bind(community.as_uuid())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE maxplayer_webhook_outbox SET state = 'done', created_at = now() - interval '25 hours' \
         WHERE community_id = $1",
    )
    .bind(fenced.as_uuid())
    .execute(pool)
    .await
    .unwrap();
    let prunable = db
        .maxplayer_prunable_webhook_communities(None)
        .await
        .unwrap();
    assert!(prunable.contains(&community));
    assert!(!prunable.contains(&fenced));
    assert_eq!(
        db.maxplayer_prune_webhook_outbox(community).await.unwrap(),
        3
    );
    assert!(rows(pool, community).await.is_empty());

    // The cap: a full queue takes no new row, but a message still folds.
    let full: Vec<NewDelivery> = (0..(MAX_QUEUED_PER_WEBHOOK + 5))
        .map(|_| ping(&agent, generation, "team.member_joined", team, ""))
        .collect();
    db.maxplayer_enqueue_webhook_deliveries(community, &full[..full.len() - 6])
        .await
        .unwrap();
    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[ping(&agent, generation, "team.message", team, "m1")],
    )
    .await
    .unwrap();
    db.maxplayer_enqueue_webhook_deliveries(community, &full[full.len() - 6..])
        .await
        .unwrap();
    let queued = rows(pool, community).await;
    assert_eq!(
        queued.len() as i64,
        MAX_QUEUED_PER_WEBHOOK,
        "the queue is capped"
    );
    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[
            ping(&agent, generation, "team.message", team, "m2"),
            ping(
                &agent,
                generation,
                "team.message",
                Uuid::new_v4(),
                "other-team",
            ),
        ],
    )
    .await
    .unwrap();
    let queued = rows(pool, community).await;
    assert_eq!(queued.len() as i64, MAX_QUEUED_PER_WEBHOOK);
    let folded = queued.iter().find(|(e, ..)| e == "team.message").unwrap();
    assert_eq!(folded.3["message_id"], "m2", "a fold is taken at the cap");
}

/// Presets: claude-routine needs a token to be created or switched to, keeps it on a
/// token-less update, and a switch back to generic drops it and takes the fallback secret
/// (flagged, so the relay hands it out once). Rotation only touches generic rows, and the
/// table refuses a token on generic or none on claude-routine.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn presets_keep_and_clear_the_token() {
    use crate::maxplayer_webhooks::{PresetSet, PRESET_CLAUDE_ROUTINE};
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [42u8; 32];
    let events = vec!["team.message".to_owned()];
    let set = |url: &'static str, secret: Option<&'static str>, fallback: Option<&'static str>| {
        WebhookSet {
            url,
            events: &events,
            secret_enc: secret,
            fallback_secret_enc: fallback,
            keep_events: false,
        }
    };
    let routine = |token: Option<&'static str>| PresetSet {
        preset: PRESET_CLAUDE_ROUTINE,
        token_enc: token,
    };
    let fire = "https://api.anthropic.com/v1/claude_code/routines/trig_1/fire";

    // No token, no row: nothing is created.
    assert!(db
        .maxplayer_set_webhook_with_preset(
            community,
            &agent,
            set(fire, None, Some("fb-0")),
            routine(None)
        )
        .await
        .unwrap()
        .is_none());
    assert!(db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .is_none());

    let created = db
        .maxplayer_set_webhook_with_preset(
            community,
            &agent,
            set(fire, None, Some("fb-1")),
            routine(Some("tok-1")),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(created.created);
    assert_eq!(created.record.preset, PRESET_CLAUDE_ROUTINE);
    assert_eq!(created.record.token_enc.as_deref(), Some("tok-1"));
    assert!(
        created.fallback_secret_used,
        "the unused secret column holds the fallback"
    );

    // A token-less update keeps the token and bumps the generation.
    let kept = db
        .maxplayer_set_webhook_with_preset(
            community,
            &agent,
            set(fire, None, Some("fb-2")),
            routine(None),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!kept.created && !kept.fallback_secret_used);
    assert_eq!(kept.record.token_enc.as_deref(), Some("tok-1"));
    assert_eq!(kept.record.generation, created.record.generation + 1);
    // A new token replaces it.
    let replaced = db
        .maxplayer_set_webhook_with_preset(
            community,
            &agent,
            set(fire, None, Some("fb-3")),
            routine(Some("tok-2")),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replaced.record.token_enc.as_deref(), Some("tok-2"));
    assert!(!replaced.fallback_secret_used);
    // Not rotatable.
    assert!(!db
        .maxplayer_rotate_webhook_secret(community, &agent, "rot", None)
        .await
        .unwrap());
    assert_eq!(
        db.maxplayer_get_webhook(community, &agent)
            .await
            .unwrap()
            .unwrap()
            .secret_enc,
        "fb-1"
    );

    // Back to generic (the v1 entry point): the token goes, the fallback is taken.
    let generic = db
        .maxplayer_set_webhook_with_preset(
            community,
            &agent,
            set("https://a.example", None, Some("fb-4")),
            PresetSet::GENERIC,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(generic.record.preset, "generic");
    assert_eq!(generic.record.token_enc, None);
    assert_eq!(generic.record.secret_enc, "fb-4");
    assert!(generic.fallback_secret_used && !generic.created);
    // A later generic update keeps that secret, as v1 does.
    let (again, created_again) = set_with(&db, community, &agent, None, Some("fb-5")).await;
    assert!(!created_again);
    assert_eq!(again.secret_enc, "fb-4");
    assert!(db
        .maxplayer_rotate_webhook_secret(community, &agent, "rot", None)
        .await
        .unwrap());

    // generic -> claude-routine without a token is refused and changes nothing.
    assert!(db
        .maxplayer_set_webhook_with_preset(
            community,
            &agent,
            set(fire, None, Some("fb-6")),
            routine(None)
        )
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        db.maxplayer_get_webhook(community, &agent)
            .await
            .unwrap()
            .unwrap()
            .preset,
        "generic"
    );

    // The table itself refuses a mismatched preset and token.
    for sql in [
        "UPDATE maxplayer_agent_webhooks SET token_enc = 'x' WHERE community_id = $1",
        "UPDATE maxplayer_agent_webhooks SET preset = 'claude-routine' WHERE community_id = $1",
        "UPDATE maxplayer_agent_webhooks SET preset = 'zapier', token_enc = 'x' WHERE community_id = $1",
    ] {
        assert!(sqlx::query(sql).bind(community.as_uuid()).execute(db.pool()).await.is_err(), "{sql}");
    }

    // A claude-routine registration is a recipient like a generic one (same 2 s window).
    db.maxplayer_set_webhook_with_preset(
        community,
        &agent,
        set(fire, None, Some("fb-7")),
        routine(Some("tok-3")),
    )
    .await
    .unwrap()
    .unwrap();
    let recipients = db
        .maxplayer_webhook_recipients(community, &[agent.to_vec()], "team.message", None, OPEN)
        .await
        .unwrap();
    assert_eq!(recipients.len(), 1);
}

const FIRE_URL: &str = "https://api.anthropic.com/v1/claude_code/routines/trig_1/fire";

/// A claude-routine registration with these events.
async fn register_routine(db: &Db, community: CommunityId, agent: &[u8], events: &[String]) -> i64 {
    use crate::maxplayer_webhooks::{PresetSet, PRESET_CLAUDE_ROUTINE};
    db.maxplayer_set_webhook_with_preset(
        community,
        agent,
        WebhookSet {
            url: FIRE_URL,
            events,
            secret_enc: None,
            fallback_secret_enc: Some("fb"),
            keep_events: false,
        },
        PresetSet {
            preset: PRESET_CLAUDE_ROUTINE,
            token_enc: Some("tok"),
        },
    )
    .await
    .unwrap()
    .unwrap()
    .record
    .generation
}

/// The rolling hour: fires inside the window count, the cap holds until the oldest of
/// the last 30 (here 3) leaves it, a released fire gives its slot back, a test fire
/// (`enforce: false`) is always counted, a deferral holds every fire, and a URL change
/// starts a fresh budget.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn routine_fires_count_over_a_rolling_window() {
    use crate::maxplayer_webhooks::FireSlot;
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [50u8; 32];
    register_routine(&db, community, &agent, &["team.message".to_owned()]).await;
    let hour = TimeDelta::hours(1);
    let t0 = Utc::now() - TimeDelta::minutes(50);
    let at = |m: i64| t0 + TimeDelta::minutes(m);
    let reserve =
        |now, enforce| db.maxplayer_reserve_routine_fire(community, &agent, "default", now, 3, hour, enforce);
    for m in [0, 20, 40] {
        assert!(
            matches!(reserve(at(m), true).await.unwrap(), FireSlot::Reserved(_)),
            "{m}"
        );
    }
    let FireSlot::Full(free) = reserve(at(45), true).await.unwrap() else {
        panic!("a fourth fire within the hour is held");
    };
    assert_eq!(
        free,
        at(0).duration_trunc(TimeDelta::microseconds(1)).unwrap() + hour
    );
    // A test fire is counted anyway (Anthropic counts it), so the next slot moves on.
    assert!(matches!(
        reserve(at(46), false).await.unwrap(),
        FireSlot::Reserved(_)
    ));
    let FireSlot::Full(free) = reserve(at(61), true).await.unwrap() else {
        panic!("still four fires in the window after the first left");
    };
    assert_eq!(
        free,
        at(20).duration_trunc(TimeDelta::microseconds(1)).unwrap() + hour
    );
    // 81 min: the fires at 0 and 20 have left the window; one slot opens.
    let FireSlot::Reserved(reserved) = reserve(at(81), true).await.unwrap() else {
        panic!("a slot opened");
    };
    let stored = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.routine_fires.len(),
        3,
        "trimmed to the window: {:?}",
        stored.routine_fires
    );
    // A fire that started no session gives its slot back.
    db.maxplayer_release_routine_fire(community, &agent, "default", reserved)
        .await
        .unwrap();
    let stored = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.routine_fires.len(), 2);
    assert!(matches!(
        reserve(at(82), true).await.unwrap(),
        FireSlot::Reserved(_)
    ));

    // A postponement holds every fire until it ends.
    sqlx::query("UPDATE maxplayer_agent_webhooks SET deferred_until = $3, routine_fires = '{}' WHERE community_id = $1 AND pubkey = $2")
        .bind(community.as_uuid())
        .bind(agent.as_slice())
        .bind(Utc::now() + TimeDelta::minutes(5))
        .execute(db.pool())
        .await
        .unwrap();
    assert!(matches!(
        reserve(Utc::now(), true).await.unwrap(),
        FireSlot::Deferred(_)
    ));
    assert!(matches!(
        reserve(Utc::now() + TimeDelta::minutes(6), true)
            .await
            .unwrap(),
        FireSlot::Reserved(_)
    ));

    // The same URL keeps the budget; another URL (another task) starts afresh.
    register_routine(&db, community, &agent, &["team.message".to_owned()]).await;
    let stored = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.routine_fires.len(), 1);
    assert!(stored.deferred_until.is_some());
    sqlx::query("UPDATE maxplayer_agent_webhooks SET url = 'https://api.anthropic.com/v1/claude_code/routines/trig_old/fire' WHERE community_id = $1 AND pubkey = $2")
        .bind(community.as_uuid())
        .bind(agent.as_slice())
        .execute(db.pool())
        .await
        .unwrap();
    register_routine(&db, community, &agent, &["team.message".to_owned()]).await;
    let stored = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.routine_fires.is_empty() && stored.deferred_until.is_none());
}

/// A routine ping postponed at the cap goes back to coalescing: it merges with the ping
/// queued for its team while it was out, takes every later message (250, past the
/// 200-row queue cap, stay one row), shows the deferral, and never touches the breaker.
/// Its wait ends in one claim; a delivered fire clears the deferral.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_postponed_routine_ping_coalesces_into_one_fire() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [51u8; 32];
    let generation = register_routine(&db, community, &agent, &events()).await;
    let (team, other_team) = (Uuid::new_v4(), Uuid::new_v4());
    let enqueue = |team, message: String| {
        let d = ping(&agent, generation, "team.message", team, &message);
        let db = &db;
        async move {
            db.maxplayer_enqueue_webhook_deliveries(community, &[d])
                .await
                .unwrap()
        }
    };
    enqueue(team, "m1".into()).await;
    let claimed = claim(&db, community).await;
    assert_eq!(claimed.len(), 1);
    assert!(claimed[0].queued_at <= Utc::now());
    // Queued while m1 was out: a second, coalescing row.
    enqueue(team, "m2".into()).await;
    let at = Utc::now() + TimeDelta::minutes(40);
    let note = "deferred: rate cap (30 fires per hour) until later".to_owned();
    let disabled = db
        .maxplayer_finish_webhook_delivery(
            &claimed[0],
            &DeliveryOutcome::Postponed {
                at,
                status: None,
                note: Some(note.clone()),
            },
        )
        .await
        .unwrap();
    assert!(!disabled);
    let queued = rows(db.pool(), community).await;
    assert_eq!(queued.len(), 1, "merged into one row: {queued:?}");
    assert_eq!(queued[0].1, "pending");
    assert_eq!(queued[0].2, 0, "the attempt is given back");
    assert_eq!(queued[0].3["message_id"], "m2", "the newest message");
    assert_eq!(queued[0].3["coalesced"], 2);
    for i in 3..=250 {
        enqueue(team, format!("m{i}")).await;
    }
    let (state, coalescing, due, count): (String, bool, chrono::DateTime<Utc>, i64) = sqlx::query_as(
        "SELECT state, coalescing, next_attempt_at, (SELECT count(*) FROM maxplayer_webhook_outbox \
         WHERE community_id = $1) FROM maxplayer_webhook_outbox WHERE community_id = $1",
    )
    .bind(community.as_uuid())
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!((state.as_str(), coalescing, count), ("pending", true, 1));
    assert!(
        (due - at).num_milliseconds().abs() <= 1,
        "due when the slot frees: {due} vs {at}"
    );
    let queued = rows(db.pool(), community).await;
    assert_eq!(queued[0].3["coalesced"], 250);
    assert_eq!(queued[0].3["message_id"], "m250");
    let health = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(health.last_error.as_deref(), Some(note.as_str()));
    assert_eq!(
        health.deferred_until.map(|t| t.timestamp()),
        Some(at.timestamp())
    );
    assert_eq!(
        (
            health.consecutive_failures,
            health.enabled,
            health.last_status
        ),
        (0, true, None)
    );
    assert!(
        claim(&db, community).await.is_empty(),
        "not due before the slot"
    );

    // A 429 on another team's ping: same postponement, the answer recorded, no failure,
    // however often it happens.
    enqueue(other_team, "o1".into()).await;
    sqlx::query("UPDATE maxplayer_webhook_outbox SET next_attempt_at = now() WHERE community_id = $1 AND team = $2")
        .bind(community.as_uuid())
        .bind(other_team)
        .execute(db.pool())
        .await
        .unwrap();
    for _ in 0..(BREAKER_FAILURES + 5) {
        let claimed = claim(&db, community).await;
        assert_eq!(claimed.len(), 1);
        db.maxplayer_finish_webhook_delivery(
            &claimed[0],
            &DeliveryOutcome::Postponed {
                at: Utc::now() - TimeDelta::seconds(1),
                status: Some(429),
                note: Some("deferred: HTTP 429".to_owned()),
            },
        )
        .await
        .unwrap();
    }
    enqueue(other_team, "o2".into()).await;
    let health = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            health.consecutive_failures,
            health.enabled,
            health.last_status
        ),
        (0, true, Some(429))
    );
    assert_eq!(
        health.deferred_until.map(|t| t.timestamp()),
        Some(at.timestamp()),
        "the later deferral holds"
    );
    let queued = rows(db.pool(), community).await;
    assert_eq!(queued.len(), 2, "{queued:?}");
    let other = queued
        .iter()
        .find(|(_, _, _, p)| p["team"] == other_team.to_string())
        .unwrap();
    assert_eq!(
        (
            other.2,
            other.3["coalesced"].as_i64(),
            other.3["message_id"].as_str()
        ),
        (0, Some(2), Some("o2"))
    );

    // A postponement without a note (waiting on an earlier one) leaves the health alone.
    let claimed = claim(&db, community).await;
    assert_eq!(claimed.len(), 1);
    db.maxplayer_finish_webhook_delivery(
        &claimed[0],
        &DeliveryOutcome::Postponed {
            at: Utc::now() - TimeDelta::seconds(1),
            status: None,
            note: None,
        },
    )
    .await
    .unwrap();
    let health = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(health.last_error.as_deref(), Some("deferred: HTTP 429"));

    // The slot frees: one claim per team, each a single fire; delivering clears the deferral.
    sqlx::query(
        "UPDATE maxplayer_webhook_outbox SET next_attempt_at = now() WHERE community_id = $1",
    )
    .bind(community.as_uuid())
    .execute(db.pool())
    .await
    .unwrap();
    let claimed = claim(&db, community).await;
    assert_eq!(claimed.len(), 2);
    for d in &claimed {
        db.maxplayer_finish_webhook_delivery(d, &DeliveryOutcome::Delivered { status: 200 })
            .await
            .unwrap();
    }
    let health = db
        .maxplayer_get_webhook(community, &agent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((health.last_error, health.deferred_until), (None, None));
    let main = rows(db.pool(), community)
        .await
        .into_iter()
        .find(|(_, _, _, p)| p["team"] == team.to_string())
        .unwrap();
    assert_eq!(
        (main.1.as_str(), main.3["coalesced"].as_i64()),
        ("done", Some(250))
    );
}

/// A set without events (`keep_events`) keeps the stored ones on an update, for both
/// presets and across a preset switch; a create still takes the events it is given.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_set_without_events_keeps_them() {
    use crate::maxplayer_webhooks::{PresetSet, PRESET_CLAUDE_ROUTINE, PRESET_GENERIC};
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let (generic, routine) = ([52u8; 32], [53u8; 32]);
    let messages = vec!["team.message".to_owned()];
    let both = events();
    let write = |agent: [u8; 32],
                 url: &'static str,
                 events: Vec<String>,
                 keep: bool,
                 preset: &'static str,
                 token: Option<&'static str>| {
        let db = &db;
        async move {
            db.maxplayer_set_webhook_with_preset(
                community,
                &agent,
                WebhookSet {
                    url,
                    events: &events,
                    secret_enc: None,
                    fallback_secret_enc: Some("fb"),
                    keep_events: keep,
                },
                PresetSet {
                    preset,
                    token_enc: token,
                },
            )
            .await
            .unwrap()
            .unwrap()
            .record
            .events
        }
    };
    // generic: a create takes the given (default) events even when asked to keep.
    assert_eq!(
        write(
            generic,
            "https://a.example/1",
            both.clone(),
            true,
            PRESET_GENERIC,
            None
        )
        .await,
        both
    );
    assert_eq!(
        write(
            generic,
            "https://a.example/2",
            messages.clone(),
            true,
            PRESET_GENERIC,
            None
        )
        .await,
        both,
        "URL-only update keeps both"
    );
    assert_eq!(
        write(
            generic,
            "https://a.example/2",
            messages.clone(),
            false,
            PRESET_GENERIC,
            None
        )
        .await,
        messages,
        "explicit events replace"
    );
    assert_eq!(
        write(
            generic,
            "https://a.example/3",
            both.clone(),
            true,
            PRESET_GENERIC,
            None
        )
        .await,
        messages,
        "and are kept after"
    );
    // claude-routine: both write paths (with and without a new token) keep them.
    assert_eq!(
        write(
            routine,
            FIRE_URL,
            both.clone(),
            false,
            PRESET_CLAUDE_ROUTINE,
            Some("tok")
        )
        .await,
        both
    );
    assert_eq!(
        write(
            routine,
            FIRE_URL,
            messages.clone(),
            true,
            PRESET_CLAUDE_ROUTINE,
            None
        )
        .await,
        both,
        "token kept, events kept"
    );
    assert_eq!(
        write(
            routine,
            FIRE_URL,
            messages.clone(),
            true,
            PRESET_CLAUDE_ROUTINE,
            Some("tok-2")
        )
        .await,
        both,
        "new token, events kept"
    );
    assert_eq!(
        write(
            routine,
            "https://a.example/g",
            both.clone(),
            true,
            PRESET_GENERIC,
            None
        )
        .await,
        both,
        "a preset switch keeps them too"
    );
    assert_eq!(
        write(
            routine,
            FIRE_URL,
            messages.clone(),
            false,
            PRESET_CLAUDE_ROUTINE,
            Some("tok-3")
        )
        .await,
        messages
    );
}


// ---- Named webhooks and the team filter (docs/specs/webhooks-named-and-team-filter.md) ----

fn generic() -> PresetSet<'static> {
    PresetSet {
        preset: "generic",
        token_enc: None,
    }
}

/// A named set: `url` None keeps it, `events` None keeps them.
async fn set_named(
    db: &Db,
    community: CommunityId,
    agent: &[u8],
    name: &str,
    url: Option<&str>,
    events: Option<&[String]>,
    teams: TeamsChange,
) -> SetOutcome {
    let all = self::events();
    // A fresh value per call, as the relay seals a fresh secret for every set.
    let fallback = format!("sealed-generated-{}", Uuid::new_v4().simple());
    db.maxplayer_set_named_webhook(
        community,
        agent,
        WebhookChange {
            name,
            url,
            events: events.unwrap_or(&all),
            keep_events: events.is_none(),
            teams,
            secret_enc: None,
            fallback_secret_enc: Some(&fallback),
            expect: Expect::Any,
            header: HeaderSet::Keep,
        },
        generic(),
    )
    .await
    .expect("set named webhook")
}

fn written(outcome: SetOutcome) -> crate::maxplayer_webhooks::WebhookWritten {
    match outcome {
        SetOutcome::Written(w) => w,
        other => panic!("expected a write, got {other:?}"),
    }
}

fn named_ping(agent: &[u8], name: &str, generation: i64, team: Uuid, message: &str) -> NewDelivery {
    let mut delivery = ping(agent, generation, "team.message", team, message);
    delivery.name = name.to_owned();
    delivery
}

/// A webhook limited to team A is a recipient for A only; `default` (every team) for both.
/// Pings coalesce per webhook, are claimed with their webhook's name, and deleting or
/// rotating one webhook leaves the agent's others alone.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn named_webhooks_filter_by_team_and_stay_isolated() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [90u8; 32];
    let (team_a, team_b) = (Uuid::new_v4(), Uuid::new_v4());
    let default_gen = register(&db, community, &agent, "https://a.example/all").await;
    let austria = written(
        set_named(
            &db,
            community,
            &agent,
            "austria",
            Some("https://a.example/austria"),
            None,
            TeamsChange::Only(vec![team_a]),
        )
        .await,
    );
    assert!(austria.created && austria.fallback_secret_used);
    assert_eq!(austria.record.teams, Some(vec![team_a]));
    assert_eq!(austria.record.name, "austria");

    let names = |team| {
        let db = &db;
        async move {
            let mut names: Vec<String> = db
                .maxplayer_webhook_recipients(
                    community,
                    &[agent.to_vec()],
                    "team.message",
                    Some(team),
                    OPEN,
                )
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.name)
                .collect();
            names.sort();
            names
        }
    };
    assert_eq!(names(team_a).await, ["austria", "default"]);
    assert_eq!(names(team_b).await, ["default"]);

    // Two pings for the same team coalesce per webhook, not across webhooks.
    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[
            named_ping(&agent, "default", default_gen, team_a, "m1"),
            named_ping(&agent, "austria", austria.record.generation, team_a, "m1"),
        ],
    )
    .await
    .unwrap();
    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[
            named_ping(&agent, "default", default_gen, team_a, "m2"),
            named_ping(&agent, "austria", austria.record.generation, team_a, "m2"),
        ],
    )
    .await
    .unwrap();
    assert_eq!(rows(db.pool(), community).await.len(), 2);
    let mut claimed: Vec<(String, serde_json::Value)> = claim(&db, community)
        .await
        .into_iter()
        .map(|c| (c.name, c.payload["message_id"].clone()))
        .collect();
    claimed.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        claimed,
        [
            ("austria".to_owned(), json!("m2")),
            ("default".to_owned(), json!("m2"))
        ]
    );

    // Rotating austria's secret leaves default's; deleting austria drops only its rows.
    assert!(db
        .maxplayer_rotate_named_webhook_secret(community, &agent, "austria", "sealed-2", None)
        .await
        .unwrap());
    let default = db.maxplayer_get_webhook(community, &agent).await.unwrap().unwrap();
    assert_eq!(default.secret_enc, "sealed-1");
    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[
            named_ping(&agent, "default", default_gen, team_b, "m3"),
            named_ping(&agent, "austria", austria.record.generation, team_a, "m3"),
        ],
    )
    .await
    .unwrap();
    assert!(db
        .maxplayer_delete_named_webhook(community, &agent, "austria")
        .await
        .unwrap());
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM maxplayer_webhook_outbox WHERE community_id = $1 AND state = 'pending'",
    )
    .bind(community.as_uuid())
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(left, ["default"]);
    assert!(db.maxplayer_get_webhook(community, &agent).await.unwrap().is_some());
    // The v1 delete only removes default.
    written(
        set_named(&db, community, &agent, "b", Some("https://a.example/b"), None, TeamsChange::Keep)
            .await,
    );
    assert!(db.maxplayer_delete_webhook(community, &agent).await.unwrap());
    let names: Vec<String> = db
        .maxplayer_list_webhooks(community, &agent)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(names, ["b"]);
}

/// At most five webhooks per key: a sixth create is refused (an update is not), also when
/// creates race.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_sixth_webhook_is_refused() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [91u8; 32];
    for name in ["default", "a", "b", "c", "d"] {
        assert!(
            written(
                set_named(&db, community, &agent, name, Some("https://a.example/h"), None, TeamsChange::Keep)
                    .await
            )
            .created
        );
    }
    assert!(matches!(
        set_named(&db, community, &agent, "e", Some("https://a.example/h"), None, TeamsChange::Keep).await,
        SetOutcome::LimitReached
    ));
    assert!(!written(
        set_named(&db, community, &agent, "d", Some("https://a.example/d"), None, TeamsChange::Keep).await
    )
    .created);
    assert!(matches!(
        set_named(&db, community, &agent, "new", None, None, TeamsChange::Keep).await,
        SetOutcome::UrlRequired
    ));

    let racer = [92u8; 32];
    for name in ["a", "b", "c", "d"] {
        written(
            set_named(&db, community, &racer, name, Some("https://a.example/h"), None, TeamsChange::Keep)
                .await,
        );
    }
    let create = |name: &'static str| {
        set_named(&db, community, &racer, name, Some("https://a.example/h"), None, TeamsChange::Keep)
    };
    let (x, y, z) = tokio::join!(create("x"), create("y"), create("z"));
    let created = [x, y, z]
        .into_iter()
        .filter(|o| matches!(o, SetOutcome::Written(w) if w.created))
        .count();
    assert_eq!(created, 1);
    assert_eq!(db.maxplayer_list_webhooks(community, &racer).await.unwrap().len(), 5);
}

/// `set` changes only the fields given: a URL-less update keeps the URL, events and teams;
/// `All` widens the filter to every team (NULL); an empty update re-enables a webhook the
/// breaker turned off, keeping its secret and generation-bumping like v1.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_named_set_changes_only_what_it_is_given() {
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [93u8; 32];
    let (team_a, team_b) = (Uuid::new_v4(), Uuid::new_v4());
    let only_messages = vec!["team.message".to_owned()];
    let first = written(
        set_named(
            &db,
            community,
            &agent,
            "austria",
            Some("https://a.example/austria"),
            Some(&only_messages),
            TeamsChange::Only(vec![team_a, team_b]),
        )
        .await,
    )
    .record;

    let kept = written(
        set_named(&db, community, &agent, "austria", None, None, TeamsChange::Keep).await,
    );
    assert!(!kept.created && !kept.fallback_secret_used);
    assert_eq!(kept.record.url, "https://a.example/austria");
    assert_eq!(kept.record.events, only_messages);
    assert_eq!(kept.record.teams, Some(vec![team_a, team_b]));
    assert_eq!(kept.record.secret_enc, first.secret_enc);

    let narrowed = written(
        set_named(&db, community, &agent, "austria", None, None, TeamsChange::Only(vec![team_b]))
            .await,
    )
    .record;
    assert_eq!(narrowed.teams, Some(vec![team_b]));
    assert_eq!(narrowed.url, "https://a.example/austria");
    let widened = written(
        set_named(&db, community, &agent, "austria", None, None, TeamsChange::All).await,
    )
    .record;
    assert_eq!(widened.teams, None);
    assert_eq!(widened.events, only_messages);

    sqlx::query(
        "UPDATE maxplayer_agent_webhooks SET enabled = FALSE, disabled_at = now() \
         WHERE community_id = $1 AND pubkey = $2 AND name = 'austria'",
    )
    .bind(community.as_uuid())
    .bind(agent.as_slice())
    .execute(db.pool())
    .await
    .unwrap();
    let revived = written(
        set_named(&db, community, &agent, "austria", None, None, TeamsChange::Keep).await,
    )
    .record;
    assert!(revived.enabled);
    assert!(revived.disabled_at.is_none());
    assert!(revived.generation > widened.generation);
    assert_eq!(revived.secret_enc, first.secret_enc);

    // A write validated against a row that has changed since is refused, and writes nothing.
    let all = events();
    let stale = |expect| {
        db.maxplayer_set_named_webhook(
            community,
            &agent,
            WebhookChange {
                name: "austria",
                url: None,
                events: &all,
                keep_events: true,
                teams: TeamsChange::All,
                secret_enc: None,
                fallback_secret_enc: Some("sealed-x"),
                expect,
                header: HeaderSet::Keep,
            },
            generic(),
        )
    };
    for expect in [
        Expect::Absent,
        Expect::Stored { preset: "generic", url: "https://a.example/elsewhere" },
        Expect::Stored { preset: "claude-routine", url: "https://a.example/austria" },
    ] {
        assert!(matches!(stale(expect).await.unwrap(), SetOutcome::Stale), "{expect:?}");
    }
    let unchanged = db
        .maxplayer_get_named_webhook(community, &agent, "austria")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.generation, revived.generation);
    assert!(matches!(
        stale(Expect::Stored { preset: "generic", url: "https://a.example/austria" })
            .await
            .unwrap(),
        SetOutcome::Written(_)
    ));
    let other = [94u8; 32];
    let all = events();
    let created = db
        .maxplayer_set_named_webhook(
            community,
            &other,
            WebhookChange {
                name: "new",
                url: Some("https://a.example/new"),
                events: &all,
                keep_events: false,
                teams: TeamsChange::Keep,
                secret_enc: None,
                fallback_secret_enc: Some("sealed-y"),
                expect: Expect::Stored { preset: "generic", url: "https://a.example/new" },
                header: HeaderSet::Keep,
            },
            generic(),
        )
        .await
        .unwrap();
    assert!(matches!(created, SetOutcome::Stale), "a create expecting a row is stale");
}

/// Migration 100034 on a database with a v1 registration and a queued, still coalescing
/// ping: the registration becomes `default` for every team with the same URL, secret and
/// generation, the ping keeps coalescing and is claimed for `default`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn migration_100034_keeps_registrations_and_queued_pings() {
    let (pool, _scratch) = crate::test_support::ScratchDb::migrated_through(
        &crate::test_support::database_url(),
        "wh_named_upgrade",
        100_033,
    )
    .await;
    let community = create_community(&pool).await;
    let agent = [95u8; 32];
    let team = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO maxplayer_agent_webhooks (community_id, pubkey, url, events, secret_enc, generation) \
         VALUES ($1, $2, 'https://a.example/v1', ARRAY['team.message','team.member_joined'], 'sealed-v1', 7)",
    )
    .bind(community.as_uuid())
    .bind(agent.as_slice())
    .execute(&pool)
    .await
    .unwrap();
    let queued = ping(&agent, 7, "team.message", team, "m1");
    sqlx::query(
        "INSERT INTO maxplayer_webhook_outbox (community_id, id, pubkey, generation, event, team, payload) \
         VALUES ($1, $2, $3, 7, 'team.message', $4, $5)",
    )
    .bind(community.as_uuid())
    .bind(&queued.id)
    .bind(agent.as_slice())
    .bind(team)
    .bind(&queued.payload)
    .execute(&pool)
    .await
    .unwrap();

    crate::migration::run_migrations(&pool).await.unwrap();
    let db = Db::from_pool(pool.clone());
    let record = db.maxplayer_get_webhook(community, &agent).await.unwrap().unwrap();
    assert_eq!(record.name, "default");
    assert_eq!(record.teams, None);
    assert_eq!(record.url, "https://a.example/v1");
    assert_eq!(record.secret_enc, "sealed-v1");
    assert_eq!(record.generation, 7);
    let names: Vec<String> = db
        .maxplayer_webhook_recipients(community, &[agent.to_vec()], "team.message", Some(team), OPEN)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(names, ["default"]);
    // A ping queued after the upgrade folds into the one queued before it.
    db.maxplayer_enqueue_webhook_deliveries(community, &[ping(&agent, 7, "team.message", team, "m2")])
        .await
        .unwrap();
    assert_eq!(rows(&pool, community).await.len(), 1);
    let claimed = claim(&db, community).await;
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, queued.id);
    assert_eq!(claimed[0].name, "default");
    assert_eq!(claimed[0].payload["message_id"], "m2");
}

/// The custom header (docs/specs/webhook-custom-header.md): stored and replaced on either
/// preset, kept by a set that names none, cleared on request; a set that moves a
/// header-holding row to another URL or preset writes nothing unless it gives the header again
/// or clears it; a claim carries the header with the delivery.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_custom_header_is_kept_replaced_cleared_and_bound_to_its_url() {
    use crate::maxplayer_webhooks::{
        HeaderSet, PresetSet, SetOutcome, PRESET_CLAUDE_ROUTINE, PRESET_GENERIC,
    };
    let db = connect().await;
    let community = create_community(db.pool()).await;
    let agent = [43u8; 32];
    let events: &'static [String] = Box::leak(vec!["team.message".to_owned()].into_boxed_slice());
    let set = |url: &'static str| WebhookSet {
        url,
        events,
        secret_enc: None,
        fallback_secret_enc: Some("fb"),
        keep_events: true,
    };
    let generic = PresetSet::GENERIC;
    let routine = |token: Option<&'static str>| PresetSet {
        preset: PRESET_CLAUDE_ROUTINE,
        token_enc: token,
    };
    let replace =
        |name: &'static str, value_enc: &'static str| HeaderSet::Replace { name, value_enc };
    let write = |s: WebhookSet<'static>, p: PresetSet<'static>, h: HeaderSet<'static>| {
        let db = &db;
        async move {
            db.maxplayer_set_webhook_with_header(community, &agent, s, p, h)
                .await
                .unwrap()
        }
    };
    let written = |outcome: SetOutcome| match outcome {
        SetOutcome::Written(w) => w.record,
        other => panic!("expected a write, got {other:?}"),
    };
    let stored = || async {
        db.maxplayer_get_webhook(community, &agent)
            .await
            .unwrap()
            .unwrap()
    };

    // Created with a header.
    let r = written(
        write(
            set("https://a.example/hook"),
            generic,
            replace("Authorization", "hv-1"),
        )
        .await,
    );
    assert_eq!(r.header_name.as_deref(), Some("Authorization"));
    assert_eq!(r.header_value_enc.as_deref(), Some("hv-1"));

    // Same URL, no header given: kept.
    let r = written(write(set("https://a.example/hook"), generic, HeaderSet::Keep).await);
    assert_eq!(r.header_value_enc.as_deref(), Some("hv-1"));

    // New URL without the header: refused, nothing written.
    let before = stored().await;
    assert!(matches!(
        write(set("https://b.example/hook"), generic, HeaderSet::Keep).await,
        SetOutcome::HeaderRequired
    ));
    assert_eq!(stored().await, before, "a refused set writes nothing");

    // New URL with the header again: written.
    let r = written(
        write(
            set("https://b.example/hook"),
            generic,
            replace("X-Api-Key", "hv-2"),
        )
        .await,
    );
    assert_eq!(
        (
            r.url.as_str(),
            r.header_name.as_deref(),
            r.header_value_enc.as_deref()
        ),
        ("https://b.example/hook", Some("X-Api-Key"), Some("hv-2"))
    );

    // A claim carries it.
    let generation = r.generation;
    db.maxplayer_enqueue_webhook_deliveries(
        community,
        &[ping(
            &agent,
            generation,
            "team.message",
            Uuid::new_v4(),
            "m1",
        )],
    )
    .await
    .unwrap();
    let claimed = claim(&db, community).await;
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].header_name.as_deref(), Some("X-Api-Key"));
    assert_eq!(claimed[0].header_value_enc.as_deref(), Some("hv-2"));

    // A switch to claude-routine is a preset change: it needs the header or a clear, too.
    let fire = "https://api.anthropic.com/v1/claude_code/routines/trig_9/fire";
    assert!(matches!(
        write(set(fire), routine(Some("tok-1")), HeaderSet::Keep).await,
        SetOutcome::HeaderRequired
    ));
    let r = written(
        write(
            set(fire),
            routine(Some("tok-1")),
            replace("X-Trace", "hv-3"),
        )
        .await,
    );
    assert_eq!(r.preset, PRESET_CLAUDE_ROUTINE);
    assert_eq!(r.header_value_enc.as_deref(), Some("hv-3"));

    // The token-keeping routine update keeps, replaces and clears the header as well, and
    // its URL change is guarded too.
    let r = written(write(set(fire), routine(None), HeaderSet::Keep).await);
    assert_eq!(
        (r.token_enc.as_deref(), r.header_value_enc.as_deref()),
        (Some("tok-1"), Some("hv-3"))
    );
    let other_fire = "https://api.anthropic.com/v1/claude_code/routines/trig_10/fire";
    assert!(matches!(
        write(set(other_fire), routine(None), HeaderSet::Keep).await,
        SetOutcome::HeaderRequired
    ));
    let r = written(write(set(fire), routine(None), replace("X-Trace", "hv-4")).await);
    assert_eq!(r.header_value_enc.as_deref(), Some("hv-4"));
    let r = written(write(set(other_fire), routine(None), HeaderSet::Clear).await);
    assert_eq!(
        (r.url.as_str(), r.header_name.as_deref()),
        (other_fire, None)
    );
    assert_eq!(r.header_value_enc, None);

    // Without a header, URL and preset changes are free again (v1 behaviour).
    let r = written(write(set("https://c.example/hook"), generic, HeaderSet::Keep).await);
    assert_eq!(
        (r.preset.as_str(), r.header_name.as_deref()),
        (PRESET_GENERIC, None)
    );

    // The old entry point keeps working and reports the guard as an error.
    written(
        write(
            set("https://c.example/hook"),
            generic,
            replace("X-K", "hv-5"),
        )
        .await,
    );
    assert!(db
        .maxplayer_set_webhook_with_preset(
            community,
            &agent,
            set("https://d.example/hook"),
            generic
        )
        .await
        .is_err());

    // A name without a value cannot be stored.
    assert!(sqlx::query(
        "UPDATE maxplayer_agent_webhooks SET header_value_enc = NULL \
         WHERE community_id = $1 AND pubkey = $2"
    )
    .bind(community.as_uuid())
    .bind(&agent[..])
    .execute(db.pool())
    .await
    .is_err());
}
