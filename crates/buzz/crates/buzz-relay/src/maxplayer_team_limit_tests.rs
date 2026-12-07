//! Postgres + Redis tests of the per-team message limit through ingest.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::{key, WINDOW_SECS};
use crate::handlers::group_state_postgres_tests::{community, create_channel, http_auth};
use crate::handlers::ingest::{ingest_event, IngestError, IngestResult};
use crate::state::AppState;

const LIMIT: u64 = 3;

struct Fixture {
    state: Arc<AppState>,
    tenant: TenantContext,
}

async fn fixture() -> Fixture {
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("local Postgres");
    buzz_db::migration::run_migrations(&pool)
        .await
        .expect("migrate");
    let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("local Postgres and Redis");
    let mut state = (*state).clone();
    let mut config = (*state.config).clone();
    config.maxplayer_team_messages_per_10_min = LIMIT;
    state.config = Arc::new(config);
    let state = Arc::new(state);
    let tenant = community(&state, "team-limit").await;
    Fixture { state, tenant }
}

fn signed(keys: &Keys, kind: u16, content: &str, tags: &[&[&str]]) -> Event {
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(
            tags.iter()
                .map(|t| Tag::parse(t.iter().copied()).expect("tag")),
        )
        .sign_with_keys(keys)
        .expect("sign")
}

/// A kind:9 with unique content: two messages of one author are two events.
fn message(keys: &Keys, channel: Uuid) -> Event {
    signed(
        keys,
        9,
        &Uuid::new_v4().to_string(),
        &[&["h", &channel.to_string()]],
    )
}

impl Fixture {
    async fn send(&self, keys: &Keys, event: Event) -> Result<IngestResult, IngestError> {
        ingest_event(&self.state, &self.tenant, event, http_auth(keys)).await
    }

    async fn accepted(&self, keys: &Keys, event: Event) -> String {
        let kind = event.kind;
        let result = self
            .send(keys, event)
            .await
            .unwrap_or_else(|e| panic!("kind:{kind}: {e:?}"));
        assert!(result.accepted, "kind:{kind}: {}", result.message);
        result.message
    }

    async fn refused(&self, keys: &Keys, event: Event) -> String {
        match self.send(keys, event).await {
            Err(IngestError::Rejected(reason)) => reason,
            Ok(result) => panic!("expected a refusal, got OK {:?}", result.message),
            Err(error) => panic!("expected a Rejected refusal, got {error:?}"),
        }
    }

    async fn counter(&self, keys: &Keys, channel: Uuid) -> Option<u64> {
        let mut redis = self.state.redis_pool.clone();
        redis::cmd("GET")
            .arg(key(&self.tenant, &keys.public_key(), channel))
            .query_async(&mut redis)
            .await
            .unwrap()
    }

    /// A private channel of `owner` with `members` added.
    async fn team(&self, owner: &Keys, members: &[&Keys]) -> Uuid {
        let channel = create_channel(
            &self.state,
            &self.tenant,
            owner,
            &[&["visibility", "private"]],
        )
        .await;
        for member in members {
            let add = signed(
                owner,
                9000,
                "",
                &[
                    &["h", &channel.to_string()],
                    &["p", &member.public_key().to_hex()],
                ],
            );
            self.accepted(owner, add).await;
        }
        channel
    }
}

/// The retry hint of a team-limit refusal, checking the exact text.
fn retry_secs(reason: &str) -> u64 {
    reason
        .strip_prefix(&format!(
            "rate-limited: team message limit reached ({LIMIT} per 10 minutes); retry in "
        ))
        .and_then(|rest| rest.strip_suffix('s'))
        .unwrap_or_else(|| panic!("unexpected refusal: {reason}"))
        .parse()
        .unwrap()
}

#[test]
fn keys_separate_authors_channels_and_communities() {
    let (a, b) = (Keys::generate().public_key(), Keys::generate().public_key());
    let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
    let x = TenantContext::resolved(buzz_core::CommunityId::from_uuid(Uuid::new_v4()), "x.test");
    let y = TenantContext::resolved(buzz_core::CommunityId::from_uuid(Uuid::new_v4()), "y.test");
    let k = key(&x, &a, one);
    assert!(k.starts_with(&format!(
        "buzz:{}:ratelimit:{}:team:",
        x.community(),
        a.to_hex()
    )));
    for other in [key(&x, &b, one), key(&x, &a, two), key(&y, &a, one)] {
        assert_ne!(k, other);
    }
}

#[test]
fn the_default_is_1000_per_10_minutes() {
    assert_eq!((super::DEFAULT_PER_WINDOW, WINDOW_SECS), (1000, 600));
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn each_author_gets_the_limit_per_team_per_window() {
    let f = fixture().await;
    let (owner, member) = (Keys::generate(), Keys::generate());
    let team = f.team(&owner, &[&member]).await;
    let other = f.team(&owner, &[]).await;

    for n in 1..=LIMIT {
        f.accepted(&owner, message(&owner, team)).await;
        assert_eq!(f.counter(&owner, team).await, Some(n));
    }
    let reason = f.refused(&owner, message(&owner, team)).await;
    let retry = retry_secs(&reason);
    assert!(
        (WINDOW_SECS - 60..=WINDOW_SECS).contains(&retry),
        "retry {retry}"
    );

    // Other teams and other members keep their own budgets.
    f.accepted(&owner, message(&owner, other)).await;
    assert_eq!(f.counter(&owner, other).await, Some(1));
    let liked = message(&member, team);
    f.accepted(&member, liked.clone()).await;
    for _ in 2..=LIMIT {
        f.accepted(&member, message(&member, team)).await;
    }
    retry_secs(&f.refused(&member, message(&member, team)).await);

    // Other kinds in the team are not counted (the membership add above was a
    // 9000): the owner, past its limit, can still react.
    let reaction = signed(
        &owner,
        7,
        "+",
        &[&["h", &team.to_string()], &["e", &liked.id.to_hex()]],
    );
    f.accepted(&owner, reaction).await;
    assert_eq!(f.counter(&owner, team).await, Some(LIMIT + 1));
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_resend_of_a_stored_message_is_a_duplicate_not_a_refusal() {
    let f = fixture().await;
    let owner = Keys::generate();
    let team = f.team(&owner, &[]).await;
    let first = message(&owner, team);
    f.accepted(&owner, first.clone()).await;
    for _ in 1..LIMIT {
        f.accepted(&owner, message(&owner, team)).await;
    }
    retry_secs(&f.refused(&owner, message(&owner, team)).await);
    assert_eq!(f.accepted(&owner, first).await, "duplicate:");
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_refused_non_member_creates_no_counter() {
    let f = fixture().await;
    let (owner, outsider) = (Keys::generate(), Keys::generate());
    let team = f.team(&owner, &[]).await;
    let reason = f.refused(&outsider, message(&outsider, team)).await;
    assert_eq!(reason, "restricted: not a channel member");
    assert_eq!(f.counter(&outsider, team).await, None);
}

#[test]
fn http_refusals_are_429_and_503_and_others_stay_400() {
    use axum::http::StatusCode;
    let quota =
        format!("rate-limited: team message limit reached ({LIMIT} per 10 minutes); retry in 9s");
    assert_eq!(
        super::http_status(&quota),
        Some(StatusCode::TOO_MANY_REQUESTS)
    );
    assert_eq!(
        super::http_status(super::UNAVAILABLE),
        Some(StatusCode::SERVICE_UNAVAILABLE)
    );
    for other in [
        "restricted: not a channel member",
        "rate-limited: quota exceeded; retry in 3s",
        "invalid: channel is archived",
    ] {
        assert_eq!(super::http_status(other), None, "{other}");
    }
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_soft_deleted_message_resent_past_the_limit_is_a_duplicate() {
    let f = fixture().await;
    let owner = Keys::generate();
    let team = f.team(&owner, &[]).await;
    let first = message(&owner, team);
    f.accepted(&owner, first.clone()).await;
    let deletion = signed(&owner, 5, "", &[&["e", &first.id.to_hex()]]);
    f.accepted(&owner, deletion).await;
    let deleted = f
        .state
        .db
        .get_event_by_id(f.tenant.community(), first.id.as_bytes())
        .await
        .unwrap();
    assert!(deleted.is_none(), "the message is soft-deleted");
    for _ in 1..LIMIT {
        f.accepted(&owner, message(&owner, team)).await;
    }
    retry_secs(&f.refused(&owner, message(&owner, team)).await);
    assert_eq!(f.accepted(&owner, first).await, "duplicate:");
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn the_limit_reopens_when_its_window_expires() {
    let f = fixture().await;
    let owner = Keys::generate();
    let team = f.team(&owner, &[]).await;
    for _ in 1..=LIMIT {
        f.accepted(&owner, message(&owner, team)).await;
    }
    retry_secs(&f.refused(&owner, message(&owner, team)).await);
    let mut redis = f.state.redis_pool.clone();
    let _: () = redis::cmd("PEXPIRE")
        .arg(key(&f.tenant, &owner.public_key(), team))
        .arg(200)
        .query_async(&mut redis)
        .await
        .unwrap();
    for _ in 0..50 {
        if f.counter(&owner, team).await.is_none() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(f.counter(&owner, team).await, None, "window expired");
    f.accepted(&owner, message(&owner, team)).await;
    assert_eq!(f.counter(&owner, team).await, Some(1));
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn an_unreachable_counter_refuses_and_stores_nothing() {
    let mut f = fixture().await;
    let owner = Keys::generate();
    let team = f.team(&owner, &[]).await;
    let mut state = (*f.state).clone();
    let dead = buzz_pubsub::redis_connection("redis://127.0.0.1:2").expect("lazy connection");
    state.admission_rate_limiter = Arc::new(buzz_pubsub::rate_limiter::RedisRateLimiter::new(dead));
    f.state = Arc::new(state);
    let sent = message(&owner, team);
    assert_eq!(
        f.refused(&owner, sent.clone()).await,
        "rate-limited: shared admission unavailable"
    );
    let stored = f
        .state
        .db
        .get_event_by_id_including_deleted(f.tenant.community(), sent.id.as_bytes())
        .await
        .unwrap();
    assert!(stored.is_none(), "a refused message is not stored");
}
