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
        let channel = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by) \
             VALUES ($1, $2, $3, 'stream', 'private', $4)",
        )
        .bind(channel)
        .bind(self.tenant.community().as_uuid())
        .bind(format!("team-{}", channel.simple()))
        .bind(members[0].public_key().to_bytes().as_slice())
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
    assert_eq!(shown["consecutive_failures"], 1, "{shown}");
    assert_eq!(shown["last_status"], 503);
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
