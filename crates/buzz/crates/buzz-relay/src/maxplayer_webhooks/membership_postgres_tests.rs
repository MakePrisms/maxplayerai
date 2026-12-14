//! MAXPLAYER: which membership changes wake a team's webhooks, through the real kind:9000
//! ingest path. Only a person who was not a member joins; a no-op re-add and a role
//! change send member-added notices too, and must not ping anyone. (Advisor H5: the hook
//! sat on every member-added notice, so re-adds, role changes and unarchive pinged the
//! team.) Runs against the disposable BUZZ_TEST_DATABASE_URL with --include-ignored.
use std::time::Duration;

use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use crate::handlers::group_state_postgres_tests::{community, create_channel, http_auth};
use crate::handlers::ingest::ingest_event;

fn put_user(actor: &Keys, channel: Uuid, p: &[&str]) -> nostr::Event {
    EventBuilder::new(Kind::Custom(9000), "")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::parse(["p"].iter().chain(p.iter()).copied()).unwrap(),
        ])
        .sign_with_keys(actor)
        .expect("sign 9000")
}

/// Joined pings queued for this team, by actor.
async fn joined_pings(state: &crate::state::AppState, team: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT payload -> 'actor' ->> 'pubkey' FROM maxplayer_webhook_outbox \
         WHERE team = $1 AND event = 'team.member_joined' ORDER BY created_at, id",
    )
    .bind(team)
    .fetch_all(state.db.pool())
    .await
    .expect("read outbox")
}

/// The fan-out runs on a spawned task: wait until the count settles at `want`.
async fn settle(state: &crate::state::AppState, team: Uuid, want: usize) -> Vec<String> {
    for _ in 0..40 {
        let got = joined_pings(state, team).await;
        if got.len() >= want {
            tokio::time::sleep(Duration::from_millis(300)).await;
            return joined_pings(state, team).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    joined_pings(state, team).await
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_a_new_member_wakes_the_team() {
    let state = crate::state::tests::test_state_with_config(
        &crate::test_support::database_url(),
        |config| {
            config.maxplayer_webhooks = true;
            config.maxplayer_team_invite_pubkey = Keys::generate().public_key().to_hex();
        },
    )
    .await;
    buzz_db::migration::run_migrations(state.db.pool())
        .await
        .expect("migrate");
    let tenant = community(&state, "webhook-joins").await;
    let (owner, newcomer) = (Keys::generate(), Keys::generate());
    let team = create_channel(&state, &tenant, &owner, &[&["visibility", "private"]]).await;
    let events = vec!["team.member_joined".to_owned()];
    state
        .db
        .maxplayer_set_webhook(
            tenant.community(),
            &owner.public_key().to_bytes(),
            buzz_db::maxplayer_webhooks::WebhookSet {
                url: "https://hooks.example/owner",
                events: &events,
                secret_enc: Some("sealed"),
                fallback_secret_enc: None,
                keep_events: false,
            },
        )
        .await
        .expect("owner webhook");

    let newcomer_hex = newcomer.public_key().to_hex();
    ingest_event(
        &state,
        &tenant,
        put_user(&owner, team, &[&newcomer_hex]),
        http_auth(&owner),
    )
    .await
    .expect("add newcomer");
    assert_eq!(
        settle(&state, team, 1).await,
        vec![newcomer_hex.clone()],
        "the owner hears that the newcomer joined"
    );

    // A no-op re-add and a role change re-send the member-added notice; nobody joined.
    ingest_event(
        &state,
        &tenant,
        put_user(&owner, team, &[&newcomer_hex]),
        http_auth(&owner),
    )
    .await
    .expect("re-add");
    ingest_event(
        &state,
        &tenant,
        put_user(&owner, team, &[&newcomer_hex, "admin"]),
        http_auth(&owner),
    )
    .await
    .expect("role change");
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        joined_pings(&state, team).await.len(),
        1,
        "a re-add or role change is not a join"
    );
}
