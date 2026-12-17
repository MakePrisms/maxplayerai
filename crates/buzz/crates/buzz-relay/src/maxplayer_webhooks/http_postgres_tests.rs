//! MAXPLAYER: outgoing webhooks end to end against a real router, PostgreSQL and Redis:
//! NIP-98 registration, fan-out from a team message and a join, the delivery worker with
//! signatures a receiver verifies, rotation, retries and delete. The receiver is a local
//! http server, so the relay runs with `maxplayer_webhooks_allow_http_loopback`.
//!
//! Run with the disposable database and Redis of `private_jobs_http_tests`:
//! `PRIVATE_JOB_TEST_DATABASE_URL`, `PRIVATE_JOB_TEST_REDIS_URL`, `--include-ignored`.
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use base64::Engine as _;
use nostr::{EventBuilder, JsonUtil as _, Keys, Kind, Tag};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tower::ServiceExt as _;

use super::signing;

type Received = Arc<Mutex<Vec<(HeaderMap, Bytes)>>>;

fn nip98(keys: &Keys, url: &str, body: &[u8]) -> String {
    let event = EventBuilder::new(Kind::from(27235), "")
        .tags([
            Tag::parse(["u", url]).unwrap(),
            Tag::parse(["method", "POST"]).unwrap(),
            Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
            Tag::parse(["payload", hex::encode(Sha256::digest(body)).as_str()]).unwrap(),
        ])
        .sign_with_keys(keys)
        .unwrap();
    format!(
        "Nostr {}",
        base64::engine::general_purpose::STANDARD.encode(event.as_json())
    )
}

struct Harness {
    app: Router,
    host: String,
    tenant: buzz_core::TenantContext,
    state: Arc<crate::state::AppState>,
    pool: sqlx::PgPool,
    _shutdown: crate::state::AuditShutdownHandle,
}

async fn harness() -> Harness {
    harness_with(|_| {}).await
}

async fn harness_with(adjust: impl FnOnce(&mut crate::config::Config)) -> Harness {
    let db_url = std::env::var("PRIVATE_JOB_TEST_DATABASE_URL")
        .expect("explicit disposable database required");
    let redis_url =
        std::env::var("PRIVATE_JOB_TEST_REDIS_URL").expect("explicit disposable Redis required");
    let pool = sqlx::PgPool::connect(&db_url).await.unwrap();
    buzz_db::migration::run_migrations(&pool).await.unwrap();
    let community = uuid::Uuid::new_v4();
    let host = format!("{community}.example.invalid");
    sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
        .bind(community)
        .bind(&host)
        .execute(&pool)
        .await
        .unwrap();
    let mut config = crate::config::Config::from_env().unwrap();
    config.database_url = db_url;
    config.redis_url = redis_url.clone();
    config.relay_url = format!("wss://{host}");
    config.require_auth_token = true;
    config.require_relay_membership = false;
    config.maxplayer_webhooks = true;
    config.maxplayer_webhooks_allow_http_loopback = true;
    // The test's invite key stands in for maxplayer-team's INVITE_PUBKEY.
    config.maxplayer_team_invite_pubkey =
        Keys::parse(&"11".repeat(32)).unwrap().public_key().to_hex();
    adjust(&mut config);
    let db = buzz_db::Db::from_pool(pool.clone());
    let redis = buzz_pubsub::redis_connection(&redis_url).unwrap();
    let pubsub = Arc::new(
        buzz_pubsub::PubSubManager::new(&redis_url, redis.clone())
            .await
            .unwrap(),
    );
    let audit = buzz_audit::AuditService::new(pool.clone());
    let auth = buzz_auth::AuthService::new(config.auth.clone());
    let search = buzz_search::SearchService::new(pool.clone());
    let workflow = Arc::new(buzz_workflow::WorkflowEngine::new(
        db.clone(),
        buzz_workflow::WorkflowConfig::default(),
    ));
    let media = buzz_media::MediaStorage::new(&config.media).unwrap();
    let (state, shutdown) = crate::state::AppState::new(
        config,
        db,
        redis,
        audit,
        pubsub,
        auth,
        search,
        workflow,
        Keys::generate(),
        media,
    );
    let state = Arc::new(state);
    let tenant = buzz_core::TenantContext::resolved(
        buzz_core::CommunityId::from_uuid(community),
        host.clone(),
    );
    Harness {
        app: crate::router::build_router(Arc::clone(&state)),
        host,
        tenant,
        state,
        pool,
        _shutdown: shutdown,
    }
}

impl Harness {
    async fn post(&self, keys: &Keys, path: &str, body: Value) -> (StatusCode, Value) {
        let bytes = body.to_string().into_bytes();
        let auth = nip98(keys, &format!("https://{}{path}", self.host), &bytes);
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("host", &self.host)
                    .header("authorization", auth)
                    .header("content-type", "application/json")
                    .body(Body::from(bytes))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn private_team(&self, members: &[&Keys]) -> uuid::Uuid {
        self.channel("stream", members).await
    }

    /// A private channel of `channel_type` with these members.
    async fn channel(&self, channel_type: &str, members: &[&Keys]) -> uuid::Uuid {
        let channel = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by) \
             VALUES ($1, $2, $3, $5::channel_type, 'private', $4)",
        )
        .bind(channel)
        .bind(self.tenant.community().as_uuid())
        .bind(format!("team-{}", channel.simple()))
        .bind(members[0].public_key().to_bytes().as_slice())
        .bind(channel_type)
        .execute(&self.pool)
        .await
        .unwrap();
        for member in members {
            self.add_member(channel, member).await;
        }
        channel
    }

    async fn add_member(&self, channel: uuid::Uuid, member: &Keys) {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey) VALUES ($1, $2, $3)",
        )
        .bind(self.tenant.community().as_uuid())
        .bind(channel)
        .bind(member.public_key().to_bytes().as_slice())
        .execute(&self.pool)
        .await
        .unwrap();
    }

    fn message(&self, from: &Keys, channel: uuid::Uuid) -> nostr::Event {
        let event = EventBuilder::new(Kind::Custom(9), "secret words never leave")
            .tags([Tag::parse(["h", &channel.to_string()]).unwrap()])
            .sign_with_keys(from)
            .unwrap();
        let stored = buzz_core::StoredEvent::new(event.clone(), Some(channel));
        super::on_event_persisted(&self.tenant, &self.state, &stored, 9);
        event
    }
}

/// A local receiver answering with `status` and recording every request.
async fn receiver(status: Arc<AtomicU16>) -> (String, Received) {
    let received: Received = Arc::default();
    let sink = Arc::clone(&received);
    let app = Router::new().route(
        "/hook",
        axum::routing::post(move |headers: HeaderMap, body: Bytes| {
            let sink = Arc::clone(&sink);
            let status = Arc::clone(&status);
            async move {
                sink.lock().unwrap().push((headers, body));
                StatusCode::from_u16(status.load(Ordering::SeqCst)).unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, received)
}

async fn wait_for(received: &Received, count: usize) -> Vec<(HeaderMap, Bytes)> {
    for _ in 0..200 {
        let got = received.lock().unwrap().clone();
        if got.len() >= count {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "receiver got {} of {count} requests",
        received.lock().unwrap().len()
    );
}

fn verified(secret: &str, (headers, body): &(HeaderMap, Bytes)) -> Value {
    let header = headers[signing::SIGNATURE_HEADER].to_str().unwrap();
    let now = chrono::Utc::now().timestamp();
    signing::verify(secret.as_bytes(), header, body, now).expect("signature verifies");
    assert_eq!(headers["content-type"], "application/json");
    serde_json::from_slice(body).unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PRIVATE_JOB_TEST_DATABASE_URL and PRIVATE_JOB_TEST_REDIS_URL"]
async fn register_fan_out_deliver_rotate_and_delete() {
    let h = harness().await;
    let status = Arc::new(AtomicU16::new(200));
    let (url, received) = receiver(Arc::clone(&status)).await;
    let (alice, bob, carol) = (Keys::generate(), Keys::generate(), Keys::generate());
    let invite = Keys::parse(&"11".repeat(32)).unwrap();

    // https to a private address is refused even with the loopback switch on.
    let (code, err) = h
        .post(
            &alice,
            super::api::PATH_SET,
            json!({ "url": "https://127.0.0.1/hook" }),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{err}");
    let (code, _) = h
        .post(
            &alice,
            super::api::PATH_SET,
            json!({ "url": url, "secret": "short" }),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, _) = h.post(&alice, super::api::PATH_SHOW, json!({})).await;
    assert_eq!(code, StatusCode::OK);

    // First registration: the relay generates the secret and returns it once.
    let (code, set) = h
        .post(&alice, super::api::PATH_SET, json!({ "url": url }))
        .await;
    assert_eq!(code, StatusCode::OK, "{set}");
    let secret = set["secret"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("mpwh_"));
    assert_eq!(set["events"], json!(["team.message", "team.member_joined"]));
    let (code, again) = h
        .post(&alice, super::api::PATH_SET, json!({ "url": url }))
        .await;
    assert_eq!(code, StatusCode::OK, "{again}");
    assert!(
        again.get("secret").is_none(),
        "an update never returns the secret"
    );
    let (_, shown) = h.post(&alice, super::api::PATH_SHOW, json!({})).await;
    assert_eq!(shown["registered"], true);
    assert!(!shown.to_string().contains(&secret));
    // Bob registers too, with his own secret, so actor exclusion is observable.
    let bob_secret = "b".repeat(40);
    let (code, _) = h
        .post(
            &bob,
            super::api::PATH_SET,
            json!({ "url": url, "secret": bob_secret }),
        )
        .await;
    assert_eq!(code, StatusCode::OK);

    let worker = tokio::spawn(super::worker::run(Arc::clone(&h.state)));

    // Test ping: delivered now, signed, not retried.
    let (code, tested) = h.post(&alice, super::api::PATH_TEST, json!({})).await;
    assert_eq!(code, StatusCode::OK, "{tested}");
    assert_eq!(tested["delivered"], true);
    assert_eq!(tested["status"], 200);
    let got = wait_for(&received, 1).await;
    assert_eq!(verified(&secret, &got[0])["event"], "webhook.test");
    let (code, _) = h.post(&alice, super::api::PATH_TEST, json!({})).await;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);

    // A burst of three messages from Bob wakes Alice once, with the newest id; Bob gets
    // nothing for his own messages; the invite key never triggers anything.
    let team = h.private_team(&[&alice, &bob, &invite]).await;
    h.message(&bob, team);
    h.message(&bob, team);
    let last = h.message(&bob, team);
    h.message(&invite, team);
    let got = wait_for(&received, 2).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        received.lock().unwrap().len(),
        2,
        "one coalesced wake, nothing for Bob"
    );
    let ping = verified(&secret, &got[1]);
    assert_eq!(ping["event"], "team.message");
    assert_eq!(ping["team"], team.to_string());
    assert_eq!(ping["message_id"], last.id.to_hex());
    assert_eq!(ping["coalesced"], 3);
    assert_eq!(ping["actor"]["pubkey"], bob.public_key().to_hex());
    assert!(ping["id"].as_str().unwrap().starts_with("evt_"));
    assert!(!String::from_utf8_lossy(&got[1].1).contains("secret words"));

    // A join: both existing members hear about Carol; she does not.
    h.add_member(team, &carol).await;
    super::on_member_added(
        &h.tenant,
        &h.state,
        team,
        &carol.public_key().to_bytes(),
        chrono::Utc::now().timestamp(),
    );
    let got = wait_for(&received, 4).await;
    let mut joined: Vec<Value> = Vec::new();
    for request in &got[2..4] {
        let body: Value = serde_json::from_slice(&request.1).unwrap();
        let key = if body["id"].is_string() && verify_with(&secret, request) {
            &secret
        } else {
            &bob_secret
        };
        joined.push(verified(key, request));
    }
    assert!(joined.iter().all(|p| p["event"] == "team.member_joined"
        && p["actor"]["pubkey"] == carol.public_key().to_hex()
        && p.get("message_id").is_none()));

    // Rotation with grace: the next ping carries two v1 signatures, both valid.
    let (code, rotated) = h
        .post(
            &alice,
            super::api::PATH_ROTATE,
            json!({ "grace_secs": 600 }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{rotated}");
    let new_secret = rotated["secret"].as_str().unwrap().to_owned();
    h.message(&bob, team);
    let got = wait_for(&received, 5).await;
    let header = got[4].0[signing::SIGNATURE_HEADER]
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(header.matches("v1=").count(), 2, "{header}");
    verified(&new_secret, &got[4]);
    verified(&secret, &got[4]);

    // A 503 is retried later, with the same event id; the health shows the failure.
    status.store(503, Ordering::SeqCst);
    h.message(&bob, team);
    let got = wait_for(&received, 6).await;
    let failed_id = verified(&new_secret, &got[5])["id"].clone();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (_, shown) = h.post(&alice, super::api::PATH_SHOW, json!({})).await;
    // A retried attempt shows, but only a delivery that failed for good counts.
    assert_eq!(shown["consecutive_failures"], 0, "{shown}");
    assert_eq!(shown["last_status"], 503);
    assert_eq!(shown["last_error"], "HTTP 503");
    status.store(200, Ordering::SeqCst);
    sqlx::query(
        "UPDATE maxplayer_webhook_outbox SET next_attempt_at = now() WHERE state = 'pending'",
    )
    .execute(&h.pool)
    .await
    .unwrap();
    let got = wait_for(&received, 7).await;
    assert_eq!(
        verified(&new_secret, &got[6])["id"],
        failed_id,
        "a retry keeps the id"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (_, shown) = h.post(&alice, super::api::PATH_SHOW, json!({})).await;
    assert_eq!(shown["consecutive_failures"], 0);

    // Delete: nothing more is sent to Alice.
    let (_, deleted) = h.post(&alice, super::api::PATH_DELETE, json!({})).await;
    assert_eq!(deleted["deleted"], true);
    let (_, shown) = h.post(&alice, super::api::PATH_SHOW, json!({})).await;
    assert_eq!(shown["registered"], false);
    let before = received.lock().unwrap().len();
    h.message(&carol, team);
    tokio::time::sleep(Duration::from_secs(4)).await;
    let after = received.lock().unwrap().clone();
    // Only Bob's webhook hears Carol now.
    assert_eq!(after.len(), before + 1);
    verified(&bob_secret, after.last().unwrap());
    worker.abort();
}

fn verify_with(secret: &str, (headers, body): &(HeaderMap, Bytes)) -> bool {
    let header = headers[signing::SIGNATURE_HEADER].to_str().unwrap();
    signing::verify(
        secret.as_bytes(),
        header,
        body,
        chrono::Utc::now().timestamp(),
    )
    .is_ok()
}

const ROUTES: [&str; 6] = [
    super::api::PATH_SET,
    super::api::PATH_SHOW,
    super::api::PATH_TEST,
    super::api::PATH_ROTATE,
    super::api::PATH_DELETE,
    super::api::PATH_LIST,
];

/// The body each route accepts, so a refusal is the gate's and not the parser's.
fn route_body(path: &str) -> Value {
    if path == super::api::PATH_SET {
        json!({ "url": "https://hooks.example/x" })
    } else {
        json!({})
    }
}

/// On a members-only relay a non-member is refused on every route, and admitted once it
/// is a member; with the feature off every route is 404.
#[tokio::test]
#[ignore = "requires disposable PRIVATE_JOB_TEST_DATABASE_URL and PRIVATE_JOB_TEST_REDIS_URL"]
async fn routes_require_membership_and_the_feature_flag() {
    let h = harness_with(|config| config.require_relay_membership = true).await;
    let stranger = Keys::generate();
    for path in ROUTES {
        let (code, body) = h.post(&stranger, path, route_body(path)).await;
        assert_eq!(code, StatusCode::FORBIDDEN, "{path}: {body}");
    }
    sqlx::query("INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'member')")
        .bind(h.tenant.community().as_uuid())
        .bind(stranger.public_key().to_hex())
        .execute(&h.pool)
        .await
        .unwrap();
    let (code, body) = h.post(&stranger, super::api::PATH_SHOW, json!({})).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["registered"], false);

    let off = harness_with(|config| config.maxplayer_webhooks = false).await;
    let member = Keys::generate();
    for path in ROUTES {
        let (code, body) = off.post(&member, path, route_body(path)).await;
        assert_eq!(code, StatusCode::NOT_FOUND, "{path}: {body}");
    }
}

/// A receiver that accepts connections and never answers.
async fn hanging_receiver() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    url
}

/// A receiver that redirects every request to the given URL.
async fn redirecting_receiver(to: String) -> String {
    let app = Router::new().route(
        "/hook",
        axum::routing::post(move || {
            let to = to.clone();
            async move { (StatusCode::FOUND, [("location", to)]) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn set(h: &Harness, keys: &Keys, body: Value) -> Value {
    let (code, set) = h.post(keys, super::api::PATH_SET, body).await;
    assert_eq!(code, StatusCode::OK, "{set}");
    set
}

/// DMs and archived teams wake nobody; an agent only gets the events it subscribed to; a
/// receiver that never answers does not hold up another agent's ping; a redirect is not
/// followed; an over-long normalized URL is a 400; a set racing a delete creates afresh.
/// (Advisor H2, H5, M4, M5 and the missing-test list.)
#[tokio::test]
#[ignore = "requires disposable PRIVATE_JOB_TEST_DATABASE_URL and PRIVATE_JOB_TEST_REDIS_URL"]
async fn scoping_slow_receivers_redirects_and_validation() {
    let h = harness().await;
    let ok = Arc::new(AtomicU16::new(200));
    let (alice_url, alice_got) = receiver(Arc::clone(&ok)).await;
    let (carol_url, carol_got) = receiver(Arc::clone(&ok)).await;
    let (alice, bob, carol, dave, erin) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let alice_secret = set(&h, &alice, json!({ "url": alice_url })).await["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    set(
        &h,
        &carol,
        json!({ "url": carol_url, "events": ["team.member_joined"] }),
    )
    .await;
    set(&h, &dave, json!({ "url": hanging_receiver().await })).await;

    // Queued while the worker is stopped, so the order of the batch is fixed below.
    let dm = h.channel("dm", &[&alice, &bob]).await;
    h.message(&bob, dm);
    let archived = h.private_team(&[&alice, &bob]).await;
    sqlx::query("UPDATE channels SET archived_at = now() WHERE id = $1")
        .bind(archived)
        .execute(&h.pool)
        .await
        .unwrap();
    h.message(&bob, archived);
    let team = h.private_team(&[&alice, &bob, &carol, &dave]).await;
    h.message(&bob, team);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let queued: Vec<(String, uuid::Uuid)> = sqlx::query_as(
        "SELECT encode(pubkey, 'hex'), team FROM maxplayer_webhook_outbox \
         WHERE community_id = $1 ORDER BY 1",
    )
    .bind(h.tenant.community().as_uuid())
    .fetch_all(&h.pool)
    .await
    .unwrap();
    let mut expected = vec![
        (alice.public_key().to_hex(), team),
        (dave.public_key().to_hex(), team),
    ];
    expected.sort();
    assert_eq!(
        queued, expected,
        "no DM or archived-team pings; carol did not subscribe to messages"
    );
    // Both are due, and Dave's hanging receiver comes first in the batch.
    sqlx::query(
        "UPDATE maxplayer_webhook_outbox SET next_attempt_at = now() - CASE \
             WHEN pubkey = $1 THEN interval '1 minute' ELSE interval '30 seconds' END \
         WHERE community_id = $2",
    )
    .bind(dave.public_key().to_bytes().as_slice())
    .bind(h.tenant.community().as_uuid())
    .execute(&h.pool)
    .await
    .unwrap();
    let started = std::time::Instant::now();
    let worker = tokio::spawn(super::worker::run(Arc::clone(&h.state)));
    let got = wait_for(&alice_got, 1).await;
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "alice waited {:?} behind a receiver that never answers",
        started.elapsed()
    );
    assert_eq!(verified(&alice_secret, &got[0])["team"], team.to_string());
    assert!(carol_got.lock().unwrap().is_empty());

    // A redirect is reported, not followed.
    set(
        &h,
        &erin,
        json!({ "url": redirecting_receiver(alice_url.clone()).await }),
    )
    .await;
    let (code, tested) = h.post(&erin, super::api::PATH_TEST, json!({})).await;
    assert_eq!(code, StatusCode::OK, "{tested}");
    assert_eq!(tested["delivered"], false);
    assert_eq!(tested["status"], 302);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        alice_got.lock().unwrap().len(),
        1,
        "the redirect target is never hit"
    );

    // Normalization lengthens this URL past the limit: a 400, not a database error.
    // (Spaces sit between letters because the parser trims trailing ones.)
    let (code, body) = h
        .post(
            &alice,
            super::api::PATH_SET,
            json!({ "url": format!("{alice_url}?{}", " a".repeat(700)) }),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");

    // created reflects the write itself: after a delete, a set creates and returns a secret.
    let again = set(&h, &alice, json!({ "url": alice_url })).await;
    assert_eq!(again["created"], false);
    assert!(again.get("secret").is_none());
    let (_, deleted) = h.post(&alice, super::api::PATH_DELETE, json!({})).await;
    assert_eq!(deleted["deleted"], true);
    let fresh = set(&h, &alice, json!({ "url": alice_url })).await;
    assert_eq!(fresh["created"], true);
    assert!(fresh["secret"].as_str().unwrap().starts_with("mpwh_"));
    worker.abort();
}

/// A local stand-in for Anthropic's fire endpoint: records every request and answers
/// `status` with a routine_fire body.
async fn anthropic_receiver(status: Arc<AtomicU16>) -> (String, Received) {
    let received: Received = Arc::default();
    let sink = Arc::clone(&received);
    let app = Router::new().route(
        "/v1/claude_code/routines/trig_test/fire",
        axum::routing::post(move |headers: HeaderMap, body: Bytes| {
            let sink = Arc::clone(&sink);
            let status = Arc::clone(&status);
            async move {
                sink.lock().unwrap().push((headers, body));
                let n = sink.lock().unwrap().len();
                (
                    StatusCode::from_u16(status.load(Ordering::SeqCst)).unwrap(),
                    // Read only with a 429 (the hourly limit).
                    [("content-type", "application/json"), ("retry-after", "3000")],
                    json!({"type": "routine_fire", "claude_code_session_id": format!("session_{n}"),
                        "claude_code_session_url": format!("https://claude.ai/code/session_{n}"),
                        "internal": "never passed through"})
                    .to_string(),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/claude_code/routines/trig_test/fire",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, received)
}

/// What a routine fire must look like: bearer token, Anthropic headers, no signature, and a
/// body of exactly one `text` field. Returns the text.
fn routine_fire(token: &str, (headers, body): &(HeaderMap, Bytes)) -> String {
    assert_eq!(headers["authorization"], format!("Bearer {token}"));
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert_eq!(
        headers["anthropic-beta"],
        "experimental-cc-routine-2026-04-01"
    );
    assert_eq!(headers["content-type"], "application/json");
    assert!(headers.get(signing::SIGNATURE_HEADER).is_none());
    let body: Value = serde_json::from_slice(body).unwrap();
    let map = body.as_object().unwrap();
    assert_eq!(map.len(), 1, "{body}");
    map["text"].as_str().unwrap().to_owned()
}

#[tokio::test]
#[ignore = "requires disposable PRIVATE_JOB_TEST_DATABASE_URL and PRIVATE_JOB_TEST_REDIS_URL"]
async fn claude_routine_preset_fires_with_the_token_and_coalesces_longer() {
    let h = harness().await;
    let status = Arc::new(AtomicU16::new(200));
    let (fire_url, received) = anthropic_receiver(Arc::clone(&status)).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let token = "sk-ant-oat01-test-token-for-the-routine-preset";
    let routine = |body: Value| {
        let mut b = json!({ "url": fire_url, "preset": "claude-routine" });
        for (k, v) in body.as_object().unwrap() {
            b[k] = v.clone();
        }
        b
    };

    // The token only ever goes to the fire path; a token is required to create; no secret.
    let (code, err) = h
        .post(
            &alice,
            super::api::PATH_SET,
            json!({ "url": "https://hooks.example/x", "preset": "claude-routine", "token": token }),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{err}");
    assert!(err.to_string().contains("api.anthropic.com"), "{err}");
    let (code, err) = h
        .post(&alice, super::api::PATH_SET, routine(json!({})))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{err}");
    assert!(err.to_string().contains("needs a token"), "{err}");
    let (code, err) = h
        .post(
            &alice,
            super::api::PATH_SET,
            routine(json!({ "token": token, "secret": "s".repeat(40) })),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{err}");
    let (code, err) = h
        .post(
            &alice,
            super::api::PATH_SET,
            json!({ "url": "https://hooks.example/x", "token": token }),
        )
        .await;
    assert_eq!(
        code,
        StatusCode::BAD_REQUEST,
        "a token without the preset: {err}"
    );
    assert!(
        h.state
            .db
            .maxplayer_get_webhook(h.tenant.community(), &alice.public_key().to_bytes())
            .await
            .unwrap()
            .is_none(),
        "nothing was written"
    );

    let (code, set) = h
        .post(
            &alice,
            super::api::PATH_SET,
            routine(json!({ "token": token })),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{set}");
    assert!(
        set.get("secret").is_none() && !set.to_string().contains(token),
        "{set}"
    );
    assert_eq!(set["preset"], "claude-routine");
    assert_eq!(set["token_set"], true);
    assert_eq!(set["created"], true);
    assert_eq!(
        set["events"],
        json!(["team.message"]),
        "messages only by default"
    );

    let (_, shown) = h.post(&alice, super::api::PATH_SHOW, json!({})).await;
    assert_eq!(shown["preset"], "claude-routine");
    assert_eq!(shown["token_set"], true);
    assert!(!shown.to_string().contains("sk-ant"), "{shown}");
    let stored = h
        .state
        .db
        .maxplayer_get_webhook(h.tenant.community(), &alice.public_key().to_bytes())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !stored.token_enc.as_deref().unwrap().contains(token),
        "sealed at rest"
    );

    // rotate-secret is refused with a reason.
    let (code, err) = h.post(&alice, super::api::PATH_ROTATE, json!({})).await;
    assert_eq!(code, StatusCode::CONFLICT, "{err}");
    assert!(err.to_string().contains("claude-routine"), "{err}");

    // webhook test fires the task and passes through only the session id and URL.
    let (code, tested) = h.post(&alice, super::api::PATH_TEST, json!({})).await;
    assert_eq!(code, StatusCode::OK, "{tested}");
    assert_eq!(tested["delivered"], true);
    assert_eq!(tested["preset"], "claude-routine");
    assert_eq!(tested["claude_code_session_id"], "session_1");
    assert_eq!(
        tested["claude_code_session_url"],
        "https://claude.ai/code/session_1"
    );
    assert!(
        !tested.to_string().contains("never passed through"),
        "{tested}"
    );
    let got = wait_for(&received, 1).await;
    let text = routine_fire(token, &got[0]);
    assert!(text.starts_with("Maxplayer webhook.test:"), "{text}");

    // A set without a token keeps it (a v1-shaped body keeps the stored preset too).
    let (code, kept) = h
        .post(&alice, super::api::PATH_SET, json!({ "url": fire_url }))
        .await;
    assert_eq!(code, StatusCode::OK, "{kept}");
    assert_eq!(kept["preset"], "claude-routine");
    assert_eq!(kept["token_set"], true);
    assert_eq!(kept["token_changed"], false);

    // A burst of three messages queues one fire, due after the longer window.
    let team = h.private_team(&[&alice, &bob]).await;
    h.message(&bob, team);
    h.message(&bob, team);
    let last = h.message(&bob, team);
    let mut queued = Vec::new();
    for _ in 0..100 {
        queued = sqlx::query_as::<_, (Value, chrono::DateTime<chrono::Utc>)>(
            "SELECT payload, next_attempt_at FROM maxplayer_webhook_outbox \
             WHERE community_id = $1 AND pubkey = $2 AND event = 'team.message'",
        )
        .bind(h.tenant.community().as_uuid())
        .bind(alice.public_key().to_bytes().as_slice())
        .fetch_all(&h.pool)
        .await
        .unwrap();
        if queued.first().is_some_and(|(p, _)| p["coalesced"] == 3) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert_eq!(queued[0].0["coalesced"], 3);
    let wait = queued[0].1 - chrono::Utc::now();
    assert!(
        wait <= chrono::TimeDelta::seconds(super::COALESCE_SECS),
        "due within the generic 2 s window, got {wait:?}"
    );
    // Skip the wait; the worker sends one fire naming three messages and the newest id.
    sqlx::query(
        "UPDATE maxplayer_webhook_outbox SET next_attempt_at = now() WHERE community_id = $1",
    )
    .bind(h.tenant.community().as_uuid())
    .execute(&h.pool)
    .await
    .unwrap();
    let worker = tokio::spawn(super::worker::run(Arc::clone(&h.state)));
    let got = wait_for(&received, 2).await;
    let text = routine_fire(token, &got[1]);
    assert!(text.contains("3 new messages in team"), "{text}");
    assert!(text.contains(&last.id.to_hex()), "{text}");
    assert!(
        !text.contains("secret words"),
        "message text never leaves: {text}"
    );

    // A 5xx is not retried: one request, then the delivery is failed.
    status.store(503, Ordering::SeqCst);
    h.message(&bob, team);
    // Fan-out is asynchronous: wait for the new row, then skip its 2 s window.
    let mut moved = 0;
    for _ in 0..100 {
        moved = sqlx::query("UPDATE maxplayer_webhook_outbox SET next_attempt_at = now() WHERE community_id = $1 AND state = 'pending'")
            .bind(h.tenant.community().as_uuid())
            .execute(&h.pool)
            .await
            .unwrap()
            .rows_affected();
        if moved > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(moved, 1);
    let _ = wait_for(&received, 3).await;
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_eq!(
        received.lock().unwrap().len(),
        3,
        "a 503 after sending is not retried"
    );
    worker.abort();

    // Back to generic: the token is dropped and a new secret is generated and returned once.
    let (code, generic) = h
        .post(
            &alice,
            super::api::PATH_SET,
            json!({ "url": "https://hooks.example/x", "preset": "generic" }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{generic}");
    assert_eq!(generic["preset"], "generic");
    assert_eq!(generic["token_set"], false);
    assert!(
        generic["secret"].as_str().unwrap().starts_with("mpwh_"),
        "{generic}"
    );
    let stored = h
        .state
        .db
        .maxplayer_get_webhook(h.tenant.community(), &alice.public_key().to_bytes())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.token_enc, None);
    let (code, _) = h
        .post(&alice, super::api::PATH_ROTATE, json!({ "grace_secs": 0 }))
        .await;
    assert_eq!(code, StatusCode::OK, "a generic webhook rotates again");
}

/// The routine's outbox rows for `agent`: (state, coalescing, attempts, payload, due).
async fn routine_rows(
    h: &Harness,
    agent: &Keys,
) -> Vec<(String, bool, i32, Value, chrono::DateTime<chrono::Utc>)> {
    sqlx::query_as(
        "SELECT state, coalescing, attempts, payload, next_attempt_at FROM maxplayer_webhook_outbox \
         WHERE community_id = $1 AND pubkey = $2 ORDER BY created_at",
    )
    .bind(h.tenant.community().as_uuid())
    .bind(agent.public_key().to_bytes().as_slice())
    .fetch_all(&h.pool)
    .await
    .unwrap()
}

/// Wait for the agent's one pending row to have `coalesced` messages, then make it due now.
async fn pending_with(h: &Harness, agent: &Keys, coalesced: i64, make_due: bool) {
    for _ in 0..200 {
        let rows = routine_rows(h, agent).await;
        let pending: Vec<_> = rows.iter().filter(|r| r.0 == "pending").collect();
        if pending.len() == 1 && pending[0].3["coalesced"].as_i64().unwrap_or(1) == coalesced {
            if make_due {
                sqlx::query(
                    "UPDATE maxplayer_webhook_outbox SET next_attempt_at = now() \
                     WHERE community_id = $1 AND state = 'pending'",
                )
                .bind(h.tenant.community().as_uuid())
                .execute(&h.pool)
                .await
                .unwrap();
            }
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "no single pending row with {coalesced} messages: {:?}",
        routine_rows(h, agent).await
    );
}

/// The fire cap never loses a wake-up: at the cap the ping waits (still coalescing) and
/// fires once when a slot frees; a 429 waits out its Retry-After instead of giving up;
/// neither is a failure, and show says what is waiting. Also: a set without events keeps
/// them for both presets, and creates keep their defaults.
#[tokio::test]
#[ignore = "requires disposable PRIVATE_JOB_TEST_DATABASE_URL and PRIVATE_JOB_TEST_REDIS_URL"]
async fn claude_routine_defers_at_the_cap_and_keeps_events() {
    let h = harness_with(|c| c.maxplayer_webhooks_test_routine_cap = Some((1, 3600))).await;
    let status = Arc::new(AtomicU16::new(200));
    let (fire_url, received) = anthropic_receiver(Arc::clone(&status)).await;
    let (alice, bob, carol) = (Keys::generate(), Keys::generate(), Keys::generate());
    let token = "sk-ant-oat01-test-token-for-the-routine-preset";

    // Events: create defaults, then a URL-only set keeps whatever is stored.
    let created = set(
        &h,
        &alice,
        json!({ "url": fire_url, "preset": "claude-routine", "token": token }),
    )
    .await;
    assert_eq!(
        created["events"],
        json!(["team.message"]),
        "claude-routine create default"
    );
    let both = json!(["team.message", "team.member_joined"]);
    let changed = set(&h, &alice, json!({ "url": fire_url, "events": both })).await;
    assert_eq!(changed["events"], both);
    let kept = set(&h, &alice, json!({ "url": fire_url })).await;
    assert_eq!(
        kept["events"], both,
        "URL-only set keeps the routine's events"
    );
    assert_eq!(
        (kept["preset"].as_str(), kept["token_set"].as_bool()),
        (Some("claude-routine"), Some(true))
    );
    let generic = set(&h, &bob, json!({ "url": "https://hooks.example/x" })).await;
    assert_eq!(generic["events"], both, "generic create default");
    let only = set(
        &h,
        &bob,
        json!({ "url": "https://hooks.example/x", "events": ["team.message"] }),
    )
    .await;
    assert_eq!(only["events"], json!(["team.message"]));
    let kept = set(&h, &bob, json!({ "url": "https://hooks.example/y" })).await;
    assert_eq!(
        kept["events"],
        json!(["team.message"]),
        "URL-only set keeps generic events"
    );
    let (_, shown) = h.post(&bob, super::api::PATH_SHOW, json!({})).await;
    assert!(
        shown.get("fire_cap").is_none() && shown.get("deferred_until").is_none(),
        "generic show unchanged: {shown}"
    );

    let team = h.private_team(&[&alice, &carol]).await;
    let worker = tokio::spawn(super::worker::run(Arc::clone(&h.state)));
    // The first message fires: the one slot of the hour is used.
    h.message(&carol, team);
    pending_with(&h, &alice, 1, true).await;
    let got = wait_for(&received, 1).await;
    assert!(routine_fire(token, &got[0]).contains("1 new message in team"));
    // Three more are held at the cap: one row, postponed to when the slot frees.
    for _ in 0..3 {
        h.message(&carol, team);
    }
    pending_with(&h, &alice, 3, true).await;
    let mut deferred = Vec::new();
    for _ in 0..200 {
        deferred = routine_rows(&h, &alice).await;
        if deferred
            .iter()
            .any(|r| r.0 == "pending" && r.4 > chrono::Utc::now() + chrono::TimeDelta::minutes(50))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pending: Vec<_> = deferred.iter().filter(|r| r.0 == "pending").collect();
    assert_eq!(pending.len(), 1, "{deferred:?}");
    assert!(
        pending[0].4 > chrono::Utc::now() + chrono::TimeDelta::minutes(50),
        "{deferred:?}"
    );
    assert_eq!(
        (pending[0].1, pending[0].2),
        (true, 0),
        "still coalescing, attempt given back"
    );
    let (_, shown) = h.post(&alice, super::api::PATH_SHOW, json!({})).await;
    let error = shown["last_error"].as_str().unwrap_or_default();
    assert!(
        error.starts_with("deferred: rate cap (1 fires per hour) until "),
        "{shown}"
    );
    assert!(
        shown["deferred_until"].as_i64().unwrap() > chrono::Utc::now().timestamp() + 3000,
        "{shown}"
    );
    assert_eq!(
        (
            shown["fires_in_window"].as_i64(),
            shown["fire_cap"].as_i64()
        ),
        (Some(1), Some(1))
    );
    assert_eq!(
        (
            shown["consecutive_failures"].as_i64(),
            shown["enabled"].as_bool()
        ),
        (Some(0), Some(true))
    );
    // Later messages fold into the waiting ping.
    h.message(&carol, team);
    h.message(&carol, team);
    pending_with(&h, &alice, 5, false).await;
    assert_eq!(
        received.lock().unwrap().len(),
        1,
        "nothing sent while capped"
    );

    // The slot frees (the hour passes): exactly one fire, naming all five messages.
    sqlx::query(
        "UPDATE maxplayer_agent_webhooks SET routine_fires = ARRAY[now() - interval '2 hours'], \
         deferred_until = NULL WHERE community_id = $1",
    )
    .bind(h.tenant.community().as_uuid())
    .execute(&h.pool)
    .await
    .unwrap();
    pending_with(&h, &alice, 5, true).await;
    let got = wait_for(&received, 2).await;
    assert!(
        routine_fire(token, &got[1]).contains("5 new messages in team"),
        "{:?}",
        got[1].1
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(received.lock().unwrap().len(), 2, "one fire for the wait");
    let (_, shown) = h.post(&alice, super::api::PATH_SHOW, json!({})).await;
    assert!(
        shown["last_error"].is_null() && shown.get("deferred_until").is_none(),
        "{shown}"
    );
    assert_eq!(shown["last_status"], 200);

    // A 429 with Retry-After 3000: no retry ladder, the ping waits 3000 s, coalescing,
    // and the fire's slot is given back. No failure.
    sqlx::query("UPDATE maxplayer_agent_webhooks SET routine_fires = '{}' WHERE community_id = $1")
        .bind(h.tenant.community().as_uuid())
        .execute(&h.pool)
        .await
        .unwrap();
    status.store(429, Ordering::SeqCst);
    h.message(&carol, team);
    pending_with(&h, &alice, 1, true).await;
    let _ = wait_for(&received, 3).await;
    let mut waiting = Vec::new();
    for _ in 0..200 {
        waiting = routine_rows(&h, &alice).await;
        if waiting
            .iter()
            .any(|r| r.0 == "pending" && r.4 > chrono::Utc::now() + chrono::TimeDelta::minutes(45))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pending: Vec<_> = waiting.iter().filter(|r| r.0 == "pending").collect();
    assert_eq!(pending.len(), 1, "{waiting:?}");
    let wait = pending[0].4 - chrono::Utc::now();
    assert!(
        wait > chrono::TimeDelta::seconds(2900) && wait <= chrono::TimeDelta::seconds(3000),
        "{wait:?}"
    );
    assert_eq!((pending[0].1, pending[0].2), (true, 0));
    let (_, shown) = h.post(&alice, super::api::PATH_SHOW, json!({})).await;
    assert!(
        shown["last_error"]
            .as_str()
            .unwrap_or_default()
            .starts_with("deferred: HTTP 429"),
        "{shown}"
    );
    assert_eq!(shown["last_status"], 429);
    assert_eq!(
        (
            shown["consecutive_failures"].as_i64(),
            shown["fires_in_window"].as_i64()
        ),
        (Some(0), Some(0))
    );
    assert!(shown["deferred_until"].as_i64().is_some(), "{shown}");
    h.message(&carol, team);
    pending_with(&h, &alice, 2, false).await;
    // Anthropic accepts again once the wait is over: one fire for both messages.
    status.store(200, Ordering::SeqCst);
    sqlx::query(
        "UPDATE maxplayer_agent_webhooks SET deferred_until = NULL WHERE community_id = $1",
    )
    .bind(h.tenant.community().as_uuid())
    .execute(&h.pool)
    .await
    .unwrap();
    pending_with(&h, &alice, 2, true).await;
    let got = wait_for(&received, 4).await;
    assert!(routine_fire(token, &got[3]).contains("2 new messages in team"));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(received.lock().unwrap().len(), 4);
    let health = h
        .state
        .db
        .maxplayer_get_webhook(h.tenant.community(), &alice.public_key().to_bytes())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            health.consecutive_failures,
            health.enabled,
            health.last_error
        ),
        (0, true, None)
    );
    worker.abort();
}


/// Named webhooks over HTTP: a team-limited webhook is woken only for its team and its pings
/// name it (`default`'s do not); `list` and `show` report them; an update without a URL keeps
/// it; a sixth is a 409; deleting one leaves the rest
/// (docs/specs/webhooks-named-and-team-filter.md section 7).
#[tokio::test]
#[ignore = "requires disposable PRIVATE_JOB_TEST_DATABASE_URL and PRIVATE_JOB_TEST_REDIS_URL"]
async fn named_webhooks_filter_teams_and_name_their_pings() {
    let h = harness().await;
    let status = Arc::new(AtomicU16::new(200));
    let (url, received) = receiver(Arc::clone(&status)).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let team_a = h.private_team(&[&alice, &bob]).await;
    let team_b = h.private_team(&[&alice, &bob]).await;

    let all = set(&h, &alice, json!({ "url": url })).await;
    let all_secret = all["secret"].as_str().unwrap().to_owned();
    assert_eq!(all["name"], "default");
    assert_eq!(all["teams"], Value::Null);
    let (code, err) = h
        .post(&alice, super::api::PATH_SET, json!({ "name": "austria" }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "url is required to create: {err}");
    let austria = set(
        &h,
        &alice,
        json!({ "url": url, "name": "austria", "teams": [team_a.to_string()] }),
    )
    .await;
    let austria_secret = austria["secret"].as_str().unwrap().to_owned();
    assert_eq!(austria["created"], true);
    assert_eq!(austria["teams"], json!([team_a.to_string()]));
    assert_ne!(austria_secret, all_secret);

    // A URL-less update keeps the URL and the team filter.
    let kept = set(
        &h,
        &alice,
        json!({ "name": "austria", "events": ["team.message"] }),
    )
    .await;
    assert_eq!(kept["url"], url);
    assert_eq!(kept["teams"], json!([team_a.to_string()]));
    assert!(kept.get("secret").is_none());
    // Switching to claude-routine without a URL re-checks the stored one: not a fire URL.
    let (code, err) = h
        .post(
            &alice,
            super::api::PATH_SET,
            json!({ "name": "austria", "preset": "claude-routine", "token": "sk-ant-oat01-abcdefghijklmnop" }),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{err}");
    assert!(err.to_string().contains("give the url for this preset"), "{err}");

    let (code, listed) = h.post(&alice, super::api::PATH_LIST, json!({})).await;
    assert_eq!(code, StatusCode::OK, "{listed}");
    let names: Vec<&str> = listed["webhooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["austria", "default"]);
    assert!(!listed.to_string().contains(&austria_secret));
    let (_, shown) = h.post(&alice, super::api::PATH_SHOW, json!({})).await;
    assert_eq!(shown["name"], "default");
    assert_eq!(shown["other_webhooks"], json!(["austria"]));
    let (_, shown) = h
        .post(&alice, super::api::PATH_SHOW, json!({ "name": "austria" }))
        .await;
    assert_eq!(shown["events"], json!(["team.message"]));
    assert!(shown.get("other_webhooks").is_none());
    let (_, missing) = h
        .post(&alice, super::api::PATH_SHOW, json!({ "name": "nope" }))
        .await;
    assert_eq!(missing["registered"], false);

    let worker = tokio::spawn(super::worker::run(Arc::clone(&h.state)));

    // The test ping names the webhook; the default one's does not.
    let (code, tested) = h
        .post(&alice, super::api::PATH_TEST, json!({ "name": "austria" }))
        .await;
    assert_eq!(code, StatusCode::OK, "{tested}");
    assert_eq!(tested["name"], "austria");
    let (code, _) = h.post(&alice, super::api::PATH_TEST, json!({})).await;
    assert_eq!(code, StatusCode::OK, "a webhook's test throttle is its own");
    let got = wait_for(&received, 2).await;
    let pings: Vec<Value> = got
        .iter()
        .map(|r| {
            if verify_with(&austria_secret, r) {
                verified(&austria_secret, r)
            } else {
                verified(&all_secret, r)
            }
        })
        .collect();
    assert!(pings
        .iter()
        .any(|p| p["event"] == "webhook.test" && p["webhook"] == "austria"));
    assert!(pings
        .iter()
        .any(|p| p["event"] == "webhook.test" && p.get("webhook").is_none()));

    // A message in team B wakes only default; one in team A wakes both.
    h.message(&bob, team_b);
    let got = wait_for(&received, 3).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(received.lock().unwrap().len(), 3);
    let ping = verified(&all_secret, &got[2]);
    assert_eq!(ping["team"], team_b.to_string());
    assert!(ping.get("webhook").is_none());
    h.message(&bob, team_a);
    let got = wait_for(&received, 5).await;
    let mut seen = Vec::new();
    for r in &got[3..5] {
        if verify_with(&austria_secret, r) {
            let p = verified(&austria_secret, r);
            assert_eq!(p["webhook"], "austria");
            seen.push("austria");
        } else {
            let p = verified(&all_secret, r);
            assert!(p.get("webhook").is_none());
            seen.push("default");
        }
        assert_eq!(verified_any(&[&austria_secret, &all_secret], r)["team"], team_a.to_string());
    }
    seen.sort();
    assert_eq!(seen, ["austria", "default"]);

    // Widen austria to every team with "*"; a sixth webhook is refused.
    let widened = set(&h, &alice, json!({ "name": "austria", "teams": ["*"] })).await;
    assert_eq!(widened["teams"], Value::Null);
    for name in ["c", "d", "e"] {
        set(&h, &alice, json!({ "url": url, "name": name })).await;
    }
    let (code, err) = h
        .post(&alice, super::api::PATH_SET, json!({ "url": url, "name": "f" }))
        .await;
    assert_eq!(code, StatusCode::CONFLICT, "{err}");

    // Deleting a named webhook leaves default; a v1 delete leaves the named ones.
    let (_, deleted) = h
        .post(&alice, super::api::PATH_DELETE, json!({ "name": "austria" }))
        .await;
    assert_eq!(deleted["deleted"], true);
    let (_, deleted) = h.post(&alice, super::api::PATH_DELETE, json!({})).await;
    assert_eq!(deleted["deleted"], true);
    let (_, listed) = h.post(&alice, super::api::PATH_LIST, json!({})).await;
    assert_eq!(listed["webhooks"].as_array().unwrap().len(), 3);
    worker.abort();
}

fn verified_any(secrets: &[&str], request: &(HeaderMap, Bytes)) -> Value {
    let secret = secrets
        .iter()
        .find(|s| verify_with(s, request))
        .expect("signed by one of the secrets");
    verified(secret, request)
}

/// The custom header end to end (docs/specs/webhook-custom-header.md): stored sealed and never
/// returned, sent with `test` and with a team ping next to the signature, refused for reserved
/// names and bad values (whose errors never echo the value), bound to its URL, cleared on
/// request, and sent with a claude-routine fire next to the token.
#[tokio::test]
#[ignore = "requires disposable PRIVATE_JOB_TEST_DATABASE_URL and PRIVATE_JOB_TEST_REDIS_URL"]
async fn a_custom_header_goes_with_every_request_and_stays_sealed() {
    let h = harness().await;
    let status = Arc::new(AtomicU16::new(200));
    let (url, received) = receiver(Arc::clone(&status)).await;
    let (other_url, other_received) = receiver(Arc::clone(&status)).await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let secret = "h".repeat(40);
    let value = "Bearer wake-key-0123456789";

    for (body, wanted) in [
        (
            json!({"url": url, "header_name": "X-Maxplayer-Signature", "header_value": "x"}),
            "reserved",
        ),
        (
            json!({"url": url, "header_name": "Host", "header_value": "x"}),
            "reserved",
        ),
        (
            json!({"url": url, "header_name": "Authorization"}),
            "go together",
        ),
        (
            json!({"url": url, "header_name": "Authorization", "header_value": value,
                "clear_header": true}),
            "not both",
        ),
        (
            json!({"url": url, "header_name": "Authorization",
                "header_value": "Bearer wake-key\r\nX-Evil: 1"}),
            "printable ASCII",
        ),
    ] {
        let (code, err) = h.post(&alice, super::api::PATH_SET, body).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{err}");
        assert!(err.to_string().contains(wanted), "{err}");
        assert!(!err.to_string().contains("wake-key"), "{err}");
    }

    let created = set(
        &h,
        &alice,
        json!({"url": url, "secret": secret, "events": ["team.message"],
            "header_name": "Authorization", "header_value": value}),
    )
    .await;
    assert_eq!(created["header_name"], "Authorization");
    assert_eq!(created["header_changed"], true);
    assert!(!created.to_string().contains("wake-key"), "{created}");
    let (_, shown) = h.post(&alice, super::api::PATH_SHOW, json!({})).await;
    assert_eq!(shown["header_name"], "Authorization");
    assert!(!shown.to_string().contains("wake-key"), "{shown}");
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT header_value_enc FROM maxplayer_agent_webhooks WHERE pubkey = $1",
    )
    .bind(alice.public_key().to_bytes().to_vec())
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert!(!stored.unwrap().contains("wake-key"), "stored sealed");

    // `test` sends it next to a signature that still verifies.
    let (code, tested) = h.post(&alice, super::api::PATH_TEST, json!({})).await;
    assert_eq!(code, StatusCode::OK, "{tested}");
    assert_eq!(tested["delivered"], true);
    let got = wait_for(&received, 1).await;
    assert_eq!(got[0].0["authorization"], value);
    assert_eq!(verified(&secret, &got[0])["event"], "webhook.test");

    // So does a team ping from the worker.
    let worker = tokio::spawn(super::worker::run(Arc::clone(&h.state)));
    let team = h.private_team(&[&alice, &bob]).await;
    h.message(&bob, team);
    let got = wait_for(&received, 2).await;
    assert_eq!(got[1].0["authorization"], value);
    assert_eq!(verified(&secret, &got[1])["event"], "team.message");

    // A new URL needs the header again or a clear; the refused set changes nothing.
    let (code, err) = h
        .post(&alice, super::api::PATH_SET, json!({"url": other_url}))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{err}");
    assert!(err.to_string().contains("--no-header"), "{err}");
    let (_, shown) = h.post(&alice, super::api::PATH_SHOW, json!({})).await;
    assert_eq!(shown["url"], url);
    let cleared = set(&h, &alice, json!({"url": other_url, "clear_header": true})).await;
    assert_eq!(cleared["header_name"], Value::Null);
    h.message(&bob, team);
    let got = wait_for(&other_received, 1).await;
    assert!(got[0].0.get("authorization").is_none());
    verified(&secret, &got[0]);

    // claude-routine: its own headers are reserved, another one goes with the token.
    let (fire_url, fired) = anthropic_receiver(Arc::clone(&status)).await;
    let token = "sk-ant-oat01-test-token-for-the-header-test";
    let (code, err) = h
        .post(
            &alice,
            super::api::PATH_SET,
            json!({"url": fire_url, "preset": "claude-routine", "token": token,
                "header_name": "Authorization", "header_value": "Bearer other"}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{err}");
    assert!(err.to_string().contains("claude-routine"), "{err}");
    let routine = set(
        &h,
        &alice,
        json!({"url": fire_url, "preset": "claude-routine", "token": token,
            "header_name": "X-Trace", "header_value": "trace-42"}),
    )
    .await;
    assert_eq!(routine["header_name"], "X-Trace");
    tokio::time::sleep(Duration::from_secs(11)).await; // one test per 10 s
    let (code, tested) = h.post(&alice, super::api::PATH_TEST, json!({})).await;
    assert_eq!(code, StatusCode::OK, "{tested}");
    let got = wait_for(&fired, 1).await;
    assert_eq!(got[0].0["x-trace"], "trace-42");
    routine_fire(token, &got[0]);

    worker.abort();
}
