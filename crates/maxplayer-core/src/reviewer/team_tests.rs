//! Worker-level Maxplayer Team review tests (docs/specs/maxplayer-team.md §8).
use super::*;
use crate::kinds::REVIEW_KIND;
use crate::review::private;
use nostr_relay_builder::prelude::{LocalRelay, RelayBuilder};

const CHANNEL: &str = "0b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f";

async fn send(client: &Client, who: &Keys, reviewer: &Keys, request: &crate::review::team::Request) {
    let inner = crate::gateway::nostr::event_builder(
        &request.draft(&reviewer.public_key().to_hex()).unwrap(),
    )
    .unwrap()
    .sign_with_keys(who)
    .unwrap();
    let outer = private::wrap(who, reviewer.public_key(), &inner).await.unwrap();
    client.send_event(&outer).await.unwrap();
}

async fn verdicts(client: &Client, who: &Keys, reviewer: &Keys, subject: &Subject) -> Vec<crate::review::Decision> {
    let wraps = client
        .fetch_events(
            Filter::new().kind(Kind::GiftWrap).pubkey(who.public_key()).limit(200),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    let mut out = Vec::new();
    for event in wraps {
        if let Ok(reply) = private::unwrap(who, &event).await {
            if reply.kind == Kind::Custom(REVIEW_KIND) {
                let review = wire::verify(&reply, &reviewer.public_key(), subject).unwrap();
                out.push(review.decision(subject, 500_000).unwrap());
            }
        }
    }
    out
}

async fn scenario() {
    let relay = crate::test_relay::start_default().await;
    let url = relay.url().await.to_string();
    // Exactly one provider response: a second classifier call would fail.
    let (provider, calls, http) =
        super::tests::http_provider(vec![(200, None, super::tests::response(0.01))]).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let reviewer = Keys::generate();
    let config = ServiceConfig {
        relay: url.clone(),
        signer_file: root.join("unused"),
        provider_key_file: root.join("unused"),
        database: root.join("reviews.db"),
        repositories: BTreeMap::new(),
        accepted_mints: review_mints(),
        private_git_base: Some("https://relay.example/git/".into()),
        model: "fixture".into(),
        window_seconds: 300,
    };
    let (alice, bob, author) = (Keys::generate(), Keys::generate(), Keys::generate());
    // Alice's job-review budget is spent; her team request must still be admitted.
    let store = Store::open(&config.database).unwrap();
    for _ in 0..10 {
        store.admit(&alice.public_key().to_hex(), Timestamp::now().as_secs()).unwrap();
    }
    drop(store);
    let worker = tokio::task::spawn_local(run_worker(config, reviewer.clone(), provider));
    let client = Client::new(alice.clone());
    client.add_relay(&url).await.unwrap();
    client.connect().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let message = EventBuilder::new(Kind::Custom(9), "team message text")
        .tag(Tag::parse(["h", CHANNEL]).unwrap())
        .sign_with_keys(&author)
        .unwrap();
    let request = crate::review::team::Request::message(message).unwrap();
    let subject = request.subject.clone();
    // Both members ask while the first request is still queued.
    send(&client, &alice, &reviewer, &request).await;
    send(&client, &bob, &reviewer, &request).await;
    let mut got = (vec![], vec![]);
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        got = (
            verdicts(&client, &alice, &reviewer, &subject).await,
            verdicts(&client, &bob, &reviewer, &subject).await,
        );
        if !got.0.is_empty() && !got.1.is_empty() {
            break;
        }
    }
    assert_eq!(got.0, vec![crate::review::Decision::Passed], "first requester");
    assert_eq!(got.1, vec![crate::review::Decision::Passed], "second requester, same subject");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "one classifier call");
    // More requests than the per-minute budget: every one is a cache hit, so none is
    // admitted (no rate_limited error) and none reaches the provider. Sent one at a time:
    // a requester's second request while its first is in flight is deduplicated by design.
    let mut all = vec![];
    for n in 2..=13 {
        send(&client, &alice, &reviewer, &request).await;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            all = verdicts(&client, &alice, &reviewer, &subject).await;
            if all.len() >= n {
                break;
            }
        }
        assert_eq!(all.len(), n);
    }
    assert!(all.iter().all(|d| *d == crate::review::Decision::Passed), "{all:?}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(!worker.is_finished());
    worker.abort();
    let _ = worker.await;
    http.abort();
    client.disconnect().await;
    relay.shutdown();
}

#[tokio::test]
async fn two_members_share_one_classifier_call_and_cache_hits_skip_admission() {
    tokio::task::LocalSet::new().run_until(scenario()).await;
}

async fn reviews(client: &Client, who: &Keys, reviewer: &Keys, subject: &Subject) -> Vec<Review> {
    let wraps = client
        .fetch_events(Filter::new().kind(Kind::GiftWrap).pubkey(who.public_key()).limit(200), Duration::from_secs(2))
        .await
        .unwrap();
    let mut out = Vec::new();
    for event in wraps {
        if let Ok(reply) = private::unwrap(who, &event).await {
            if reply.kind == Kind::Custom(REVIEW_KIND) {
                if let Ok(review) = wire::verify(&reply, &reviewer.public_key(), subject) {
                    out.push(review);
                }
            }
        }
    }
    out
}

/// A local media server: answers every GET with `body` when it carries a Blossom `Nostr` auth,
/// and counts the requests.
async fn media_server(body: Vec<u8>) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c = count.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut b = [0u8; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut b).await.unwrap();
                if n == 0 { break; }
                request.extend_from_slice(&b[..n]);
            }
            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let authorized = String::from_utf8_lossy(&request).to_ascii_lowercase().contains("authorization: nostr ");
            let (status, payload) = if authorized { (200, body.as_slice()) } else { (401, &b""[..]) };
            let head = format!("HTTP/1.1 {status} x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload.len());
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(payload).await;
        }
    });
    (origin, count)
}

async fn attachment_scenario() {
    use sha2::{Digest, Sha256};
    let relay = crate::test_relay::start_default().await;
    let url = relay.url().await.to_string();
    let mut png = Vec::new();
    ::image::DynamicImage::ImageRgb8(::image::RgbImage::from_pixel(300, 300, ::image::Rgb([1, 2, 3])))
        .write_to(&mut std::io::Cursor::new(&mut png), ::image::ImageFormat::Png)
        .unwrap();
    let x = hex::encode(Sha256::digest(&png));
    let (origin, downloads) = media_server(png.clone()).await;
    *assets::TEST_MEDIA_ORIGIN.lock().unwrap() = Some(origin);
    // One provider response: the PNG's image request. A second call would fail.
    let (provider, calls, http) = super::tests::http_provider(vec![(200, None, super::tests::response(0.01))]).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let reviewer = Keys::generate();
    let config = ServiceConfig {
        relay: url.clone(),
        signer_file: root.join("unused"),
        provider_key_file: root.join("unused"),
        database: root.join("reviews.db"),
        repositories: BTreeMap::new(),
        accepted_mints: review_mints(),
        private_git_base: Some("https://relay.example/git/".into()),
        model: "fixture".into(),
        window_seconds: 300,
    };
    let (alice, author) = (Keys::generate(), Keys::generate());
    let worker = tokio::task::spawn_local(run_worker(config, reviewer.clone(), provider));
    let client = Client::new(alice.clone());
    client.add_relay(&url).await.unwrap();
    client.connect().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let y = "b".repeat(64);
    let imeta = |x: &str, ext: &str, mime: &str, size: usize| {
        Tag::parse(["imeta".to_string(), format!("url /media/{x}.{ext}"), format!("m {mime}"), format!("x {x}"), format!("size {size}"), "filename photo.png".into()]).unwrap()
    };
    let message = EventBuilder::new(Kind::Custom(9), "")
        .tag(Tag::parse(["h", CHANNEL]).unwrap())
        .tag(imeta(&x, "png", "image/png", png.len()))
        .tag(imeta(&y, "mp4", "video/mp4", 1000))
        .sign_with_keys(&author)
        .unwrap();
    let wait = |subject: Subject, n: usize| {
        let (client, alice, reviewer) = (&client, &alice, &reviewer);
        async move {
            let mut got = vec![];
            for _ in 0..150 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                got = reviews(client, alice, reviewer, &subject).await;
                if got.len() >= n { break; }
            }
            got
        }
    };
    let image = crate::review::team::Request::attachment(message.clone(), &x).unwrap();
    send(&client, &alice, &reviewer, &image).await;
    let got = wait(image.subject.clone(), 1).await;
    assert_eq!(got.len(), 1, "image verdict");
    assert_eq!(got[0].decision(&image.subject, 500_000).unwrap(), crate::review::Decision::Passed);
    assert_eq!(got[0].input_sha256, x, "bound to the blob");
    assert_eq!(downloads.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    // The same subject again: a cache hit, no download, no provider call.
    send(&client, &alice, &reviewer, &image).await;
    assert_eq!(wait(image.subject.clone(), 2).await.len(), 2);
    assert_eq!(downloads.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    // Video cannot be screened: answered before any download, still bound to its blob.
    let video = crate::review::team::Request::attachment(message, &y).unwrap();
    send(&client, &alice, &reviewer, &video).await;
    let got = wait(video.subject.clone(), 1).await;
    assert_eq!(got.len(), 1, "video verdict");
    assert_eq!(got[0].decision(&video.subject, 500_000).unwrap(), crate::review::Decision::Error("unsupported_input".into()));
    assert_eq!(got[0].input_sha256, y);
    assert_eq!(downloads.load(std::sync::atomic::Ordering::SeqCst), 1);
    *assets::TEST_MEDIA_ORIGIN.lock().unwrap() = None;
    worker.abort();
    let _ = worker.await;
    http.abort();
    client.disconnect().await;
    relay.shutdown();
}

#[tokio::test]
async fn attachments_are_downloaded_once_screened_and_bound_to_their_blob() {
    tokio::task::LocalSet::new().run_until(attachment_scenario()).await;
}

/// A job-shaped `offer` inside a team bundle is refused before any fetch.
#[test]
fn team_bundle_with_job_shaped_offer_is_refused() {
    let repo = format!("{}{}", "ab".repeat(16), "0".repeat(32));
    let mut request = crate::review::team::Request::commit(&repo, &"a".repeat(64), &"c".repeat(40)).unwrap();
    // A job id as `offer`, with `event` re-bound to it, so only the team-id check can refuse it.
    request.subject.offer = "e".repeat(64);
    request.subject.event = crate::review::team_commit_event(&request.subject.offer, &"c".repeat(40));
    let json = serde_json::to_string(&request).unwrap();
    assert!(request.validate(&Keys::generate().public_key()).is_err());
    // It is still parsed as a team bundle, never as a job bundle.
    assert!(matches!(parse_bundle(&json), Ok(Bundle::Team(_))));
}

#[cfg(feature = "acp")]
#[tokio::test]
async fn direct_buzz_signed_verdict_required_even_with_team_exceptions() {
    buzz_reviewer_lab(false).await;
}

#[cfg(feature = "acp")]
#[tokio::test]
async fn direct_buzz_connector_screens_three_turns_and_denies_unsafe_messages() {
    buzz_reviewer_lab(true).await;
}

#[cfg(feature = "acp")]
async fn buzz_reviewer_lab(connector: bool) {
    tokio::task::LocalSet::new().run_until(async {
        let relay = crate::test_relay::start_default().await;
        let url = relay.url().await.to_string();
        // Each independent scenario fits the normal reviewer's per-sender budget.
        let scores: &[f64] = if connector {
            // Denied request, allowed request/denied answer, then three full turns.
            &[0.99, 0.01, 0.99, 0.01, 0.01, 0.01, 0.01, 0.01, 0.01]
        } else {
            &[0.01, 0.99]
        };
        let (provider, calls, http) = super::tests::http_provider(
            scores.iter().map(|&score| (200, None, super::tests::response(score))).collect()
        ).await;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let reviewer = Keys::generate();
        let config = ServiceConfig {
            relay: url.clone(), signer_file: root.join("unused"), provider_key_file: root.join("unused"),
            database: root.join("reviews.db"), repositories: BTreeMap::new(), accepted_mints: review_mints(),
            private_git_base: Some("https://relay.example/git/".into()), model: "fixture".into(), window_seconds: 300,
        };
        let key = reviewer.public_key().to_hex();
        let worker = tokio::task::spawn_local(run_worker(config, reviewer, provider));
        let home = crate::home::bootstrap(&root).unwrap();
        let seller = crate::seller_node::signer::spawn(&home).unwrap();
        let mut cfg = home.config;
        cfg.relay_url = url.clone();
        cfg.review.reviewers.insert(url.clone(), key.clone());
        cfg.privacy.service_pubkey = Some(key);
        cfg.review.timeout_seconds = 12;
        cfg.review.buzz_messages = true;
        cfg.review.team_message = false;
        cfg.review.skip_member_pubkeys.push(seller.public_key_hex().into());
        let client = crate::relay_transport::client(Keys::parse(&crate::home::read_key_file_hex(&root.join("key")).unwrap()).unwrap());
        client.add_relay(&url).await.unwrap();
        client.connect().await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        if connector {
            let actor = Keys::parse(&crate::home::read_key_file_hex(&root.join("key")).unwrap()).unwrap();
            crate::direct_buzz::connector::exercise_screening(actor, |event| {
                crate::review::team::buzz_pass(&cfg, &client, &seller, event)
            }).await;
        } else {
            let author = Keys::generate();
            let check = |text: &'static str| {
                let event = EventBuilder::new(Kind::Custom(9), text).tag(Tag::parse(["h", CHANNEL]).unwrap())
                    .sign_with_keys(&author).unwrap();
                crate::review::team::buzz_pass(&cfg, &client, &seller, event)
            };
            check("@expert question").await.unwrap();
            let refusal = check("proposed answer").await.unwrap_err();
            assert!(refusal.starts_with(crate::review::VERDICT_REFUSED_PREFIX), "{refusal}");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), scores.len());
        worker.abort();
        http.abort();
        client.disconnect().await;
        relay.shutdown();
    }).await;
}
