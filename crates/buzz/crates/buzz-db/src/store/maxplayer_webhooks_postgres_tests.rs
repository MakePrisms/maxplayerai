//! MAXPLAYER: PostgreSQL contract for outgoing agent webhooks: registrations, the
//! coalescing outbox, claims, outcomes and the circuit breaker. The community-deletion
//! fence and purge are covered in
//! `deletion::postgres_tests::maxplayer_webhooks_are_fenced_and_purged`.
use crate::maxplayer_webhooks::{
    ClaimedDelivery, DeliveryOutcome, NewDelivery, WebhookSet, BREAKER_FAILURES,
};
use crate::{Db, DbConfig};
use buzz_core::CommunityId;
use chrono::{TimeDelta, Utc};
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
        },
    )
    .await
    .expect("set webhook")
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
        generation,
        event: event.to_owned(),
        team: Some(team),
        payload: json!({ "id": id, "event": event, "team": team.to_string(), "message_id": message }),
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
    db.maxplayer_claim_webhook_deliveries(community, 16, Utc::now() + TimeDelta::seconds(30))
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
    let kept = db
        .maxplayer_set_webhook(
            community,
            &agent,
            WebhookSet {
                url: "https://b.example/h",
                events: &only_messages,
                secret_enc: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        kept.secret_enc, "sealed-1",
        "an update without a secret keeps it"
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

    let replaced = db
        .maxplayer_set_webhook(
            community,
            &agent,
            WebhookSet {
                url: "https://b.example/h",
                events: &only_messages,
                secret_enc: Some("sealed-3"),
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
        .maxplayer_webhook_recipients(community, &candidates, "team.message")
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
        .maxplayer_webhook_recipients(community, &candidates, "team.member_joined")
        .await
        .unwrap();
    assert_eq!(
        joins.iter().map(|r| r.pubkey.clone()).collect::<Vec<_>>(),
        vec![a.to_vec(), b.to_vec()]
    );
    assert!(db
        .maxplayer_webhook_recipients(community, &[], "team.message")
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
        .maxplayer_webhook_recipients(community, &[agent.to_vec()], "team.member_joined")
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
