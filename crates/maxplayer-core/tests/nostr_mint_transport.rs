//! `nostr://` mint transport (credits stage 1): the wallet-side connector against an in-process
//! NIP-01 relay and a SCRIPTED mint responder (canned NUT JSON, no cdk mint, no protoc). The real
//! CDK mint over relays is exercised by the `maxplayer-mint` sidecar's tests (stage 2).
#![cfg(all(unix, feature = "wallet"))]

#[path = "support/auth_gated_relay.rs"]
mod auth_gated_relay;

use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cdk::Error;
use cdk::mint_url::MintUrl;
use cdk::nuts::{CheckStateRequest, CurrencyUnit, Id, RestoreRequest, SwapRequest};
use cdk::wallet::{MintConnector, WalletSubscription};
use maxplayer_core::mint_wire::{self, REQUEST_KIND, RESPONSE_KIND, Request};
use maxplayer_core::nostr_mint::{NostrMintConnector, build_wallet_with_relays};
use nostr_relay_builder::prelude::{LocalRelay, RelayBuilder};
use nostr_sdk::nips::nip44::{self, Version};
use nostr_sdk::prelude::{
    Client, Event, EventBuilder, EventId, Filter, Keys, Kind, PublicKey, RelayMessage,
    RelayPoolNotification, Tag, Timestamp, ToBech32,
};
use serde_json::{Value, json};

/// How the scripted mint behaves.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    /// Answer every delivery.
    Answer,
    /// Ignore the FIRST delivery of each request event (a lost reply), answer later ones.
    DropFirst,
    /// Before the real answer, publish decoys: forged signer, wrong request id, wrong e-tag,
    /// malformed JSON, wrong envelope version.
    DecoysThenAnswer,
    /// Publish only decoys, never a real answer.
    DecoysOnly,
    /// Never answer.
    Silent,
    WrongVersion,
    MissingVersion,
    NonNumericVersion,
    Malformed,
    NutError,
    /// Answer every request with a transport error code.
    Err(&'static str),
}

#[derive(Default)]
struct Seen {
    /// (request event id, decrypted request) for every raw delivery.
    deliveries: Vec<(EventId, Request)>,
    /// The signer of every request delivery, in order.
    authors: Vec<PublicKey>,
}

struct Mint {
    keys: Keys,
    url: String,
    seen: Arc<Mutex<Seen>>,
    /// The mint's relay client; it reconnects on its own until shut down.
    client: Client,
}

fn canned(op: &str) -> Value {
    match op {
        mint_wire::op::INFO => json!({"name": "scripted", "nuts": {}}),
        mint_wire::op::KEYS | mint_wire::op::KEYSET => json!({"keysets": []}),
        mint_wire::op::KEYSETS => json!({"keysets": []}),
        mint_wire::op::SWAP => json!({"signatures": []}),
        mint_wire::op::CHECKSTATE => json!({"states": []}),
        mint_wire::op::RESTORE => json!({"outputs": [], "signatures": []}),
        _ => Value::Null,
    }
}

async fn reply(client: &Client, signer: &Keys, to: &Event, id: &str, plain: String, e: EventId) {
    let content = nip44::encrypt(signer.secret_key(), &to.pubkey, plain, Version::V2).unwrap();
    let _ = id;
    let event = EventBuilder::new(Kind::Custom(RESPONSE_KIND), content)
        .tag(Tag::public_key(to.pubkey))
        .tag(Tag::event(e))
        .sign_with_keys(signer)
        .unwrap();
    let _ = client.send_event(&event).await;
}

async fn start_mint(relay_url: &str, mode: Mode) -> Mint {
    start_mint_as(relay_url, mode, Keys::generate()).await
}

async fn start_mint_as(relay_url: &str, mode: Mode, keys: Keys) -> Mint {
    let client = Client::new(keys.clone());
    client.add_relay(relay_url).await.unwrap();
    // On a sign-in-required relay the scripted mint, like the real one, re-sends its REQ after
    // sign-in; on the plain local relay this never fires.
    for relay in client.relays().await.into_values() {
        maxplayer_core::relay_auth::resubscribe_on_auth(relay, "scripted-mint");
    }
    client.connect().await;
    client.wait_for_connection(Duration::from_secs(5)).await;
    let mut notifications = client.notifications();
    client
        .subscribe(
            Filter::new()
                .kind(Kind::Custom(REQUEST_KIND))
                .pubkey(keys.public_key())
                .since(Timestamp::now() - Duration::from_secs(5)),
            None,
        )
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let (k, s, c) = (keys.clone(), seen.clone(), client.clone());
    tokio::spawn(async move {
        // Raw `Message` notifications: the pool's `Event` notification dedups by event id, and a
        // re-send carries the SAME id, so only raw deliveries show it.
        while let Ok(notification) = notifications.recv().await {
            let RelayPoolNotification::Message {
                message: RelayMessage::Event { event, .. },
                ..
            } = notification
            else {
                continue;
            };
            let event: Event = event.into_owned();
            if event.kind != Kind::Custom(REQUEST_KIND) {
                continue;
            }
            let Ok(plain) = nip44::decrypt(k.secret_key(), &event.pubkey, &event.content) else {
                continue;
            };
            let Ok(request) = serde_json::from_str::<Request>(&plain) else {
                continue;
            };
            let nth = {
                let mut seen = s.lock().unwrap();
                seen.deliveries.push((event.id, request.clone()));
                seen.authors.push(event.pubkey);
                seen.deliveries
                    .iter()
                    .filter(|(id, _)| *id == event.id)
                    .count()
            };
            let ok = json!({"v": 1, "id": request.id, "ok": canned(&request.op)}).to_string();
            let decoys = |c: Client, k: Keys, event: Event, request: Request| async move {
                let forger = Keys::generate();
                reply(&c, &forger, &event, &request.id, ok_for(&request), event.id).await;
                let wrong_id =
                    json!({"v":1,"id":"not-this-one","ok":canned(&request.op)}).to_string();
                reply(&c, &k, &event, &request.id, wrong_id, event.id).await;
                reply(
                    &c,
                    &k,
                    &event,
                    &request.id,
                    ok_for(&request),
                    EventId::all_zeros(),
                )
                .await;
                reply(&c, &k, &event, &request.id, "{not json".into(), event.id).await;
                let wrong_v = json!({"v":9,"id":request.id,"ok":canned(&request.op)}).to_string();
                reply(&c, &k, &event, &request.id, wrong_v, event.id).await;
            };
            match mode {
                Mode::Silent => {}
                Mode::WrongVersion => reply(&c, &k, &event, &request.id, json!({"v":9,"id":request.id,"ok":{}}).to_string(), event.id).await,
                Mode::MissingVersion => reply(&c, &k, &event, &request.id, json!({"id":request.id,"ok":{}}).to_string(), event.id).await,
                Mode::NonNumericVersion => reply(&c, &k, &event, &request.id, json!({"v":"secret","id":request.id,"ok":{}}).to_string(), event.id).await,
                Mode::Malformed => reply(&c, &k, &event, &request.id, "{not json".into(), event.id).await,
                Mode::NutError => reply(&c, &k, &event, &request.id, json!({"v":1,"id":request.id,"err":{"code":50000,"detail":"secret\u{001b}[31m"}}).to_string(), event.id).await,
                Mode::Answer => reply(&c, &k, &event, &request.id, ok, event.id).await,
                Mode::DropFirst => {
                    if nth >= 2 {
                        reply(&c, &k, &event, &request.id, ok, event.id).await
                    }
                }
                Mode::DecoysThenAnswer => {
                    decoys(c.clone(), k.clone(), event.clone(), request.clone()).await;
                    reply(&c, &k, &event, &request.id, ok, event.id).await;
                }
                Mode::DecoysOnly => {
                    decoys(c.clone(), k.clone(), event.clone(), request.clone()).await
                }
                Mode::Err(code) => {
                    let err =
                        json!({"v":1,"id":request.id,"err":{"code":code,"detail":"scripted"}})
                            .to_string();
                    reply(&c, &k, &event, &request.id, err, event.id).await;
                }
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let url = format!("nostr://{}", keys.public_key().to_bech32().unwrap());
    Mint {
        keys,
        url,
        seen,
        client,
    }
}

fn ok_for(request: &Request) -> String {
    json!({"v": 1, "id": request.id, "ok": canned(&request.op)}).to_string()
}

async fn relay() -> (LocalRelay, String) {
    let relay = LocalRelay::new(RelayBuilder::default());
    relay.run().await.expect("relay run");
    let url = relay.url().await.to_string();
    (relay, url)
}

fn connector(mint: &Mint, relay_url: &str, window_ms: u64, resend_ms: u64) -> NostrMintConnector {
    NostrMintConnector::new(
        &MintUrl::from_str(&mint.url).unwrap(),
        vec![relay_url.to_owned()],
    )
    .unwrap()
    .with_timing(
        Duration::from_millis(window_ms),
        Duration::from_millis(resend_ms),
        Duration::from_secs(3),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_every_holder_op_round_trips_through_the_connector() {
    let (_relay, relay_url) = relay().await;
    let mint = start_mint(&relay_url, Mode::Answer).await;
    let c = connector(&mint, &relay_url, 5_000, 1_000);

    assert_eq!(
        c.get_mint_info().await.expect("info").name.as_deref(),
        Some("scripted")
    );
    assert!(c.get_mint_keys().await.expect("keys").is_empty());
    assert!(
        c.get_mint_keysets()
            .await
            .expect("keysets")
            .keysets
            .is_empty()
    );
    let id = Id::from_str("009a1f293253e41e").unwrap();
    assert!(matches!(
        c.get_mint_keyset(id).await,
        Err(Error::UnknownKeySet)
    ));
    assert!(
        c.post_swap(SwapRequest::new(vec![], vec![]))
            .await
            .expect("swap")
            .signatures
            .is_empty()
    );
    assert!(
        c.post_check_state(CheckStateRequest { ys: vec![] })
            .await
            .expect("checkstate")
            .states
            .is_empty()
    );
    assert!(
        c.post_restore(RestoreRequest { outputs: vec![] })
            .await
            .expect("restore")
            .signatures
            .is_empty()
    );

    let seen = mint.seen.lock().unwrap();
    let ops: Vec<&str> = seen.deliveries.iter().map(|(_, r)| r.op.as_str()).collect();
    assert_eq!(
        ops,
        [
            "info",
            "keys",
            "keysets",
            "keyset",
            "swap",
            "checkstate",
            "restore"
        ]
    );
    let keyset_body = &seen.deliveries[3].1.body;
    assert_eq!(keyset_body["id"], json!("009a1f293253e41e"));
    // A fresh throwaway client key per request: relays can't tie requests together.
    assert!(seen.deliveries.iter().all(|(_, r)| r.v == 1 && r.exp > 0));
    let _ = &mint.keys;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_forged_wrong_id_wrong_tag_malformed_and_wrong_version_replies_are_ignored() {
    let (_relay, relay_url) = relay().await;
    let mint = start_mint(&relay_url, Mode::DecoysThenAnswer).await;
    let c = connector(&mint, &relay_url, 5_000, 1_000);
    let info = c
        .get_mint_info()
        .await
        .expect("the real answer after the decoys");
    assert_eq!(info.name.as_deref(), Some("scripted"));

    // Decoys alone never produce a result: the request ends ambiguous.
    let (_relay2, relay_url2) = relay().await;
    let decoys = start_mint(&relay_url2, Mode::DecoysOnly).await;
    let c = connector(&decoys, &relay_url2, 1_500, 400);
    let error = c
        .post_swap(SwapRequest::new(vec![], vec![]))
        .await
        .expect_err("no valid reply");
    assert!(matches!(error, Error::Timeout), "{error:?}");
    assert!(!error.is_definitive_failure());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_a_lost_reply_is_recovered_by_an_identical_resend() {
    let (_relay, relay_url) = relay().await;
    let mint = start_mint(&relay_url, Mode::DropFirst).await;
    let c = connector(&mint, &relay_url, 5_000, 500);
    let swap = c
        .post_swap(SwapRequest::new(vec![], vec![]))
        .await
        .expect("answered on the re-send");
    assert!(swap.signatures.is_empty());

    let seen = mint.seen.lock().unwrap();
    assert!(
        seen.deliveries.len() >= 2,
        "a re-send happened: {}",
        seen.deliveries.len()
    );
    let (first_event, first_request) = &seen.deliveries[0];
    for (event, request) in &seen.deliveries {
        assert_eq!(
            event, first_event,
            "the re-send is the IDENTICAL signed event"
        );
        assert_eq!(request, first_request, "one logical request id");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_no_reply_is_an_ambiguous_timeout_after_the_window() {
    let (_relay, relay_url) = relay().await;
    let mint = start_mint(&relay_url, Mode::Silent).await;
    let c = connector(&mint, &relay_url, 1_500, 400);
    let started = std::time::Instant::now();
    let error = c
        .post_swap(SwapRequest::new(vec![], vec![]))
        .await
        .expect_err("silent mint");
    assert!(matches!(error, Error::Timeout), "{error:?}");
    assert!(
        !error.is_definitive_failure(),
        "a missing reply must never let cdk compensate"
    );
    assert!(started.elapsed() >= Duration::from_millis(1_400));
    assert!(started.elapsed() < Duration::from_secs(6));
    let seen = mint.seen.lock().unwrap();
    assert!(seen.deliveries.len() >= 2, "re-sent within the window");
    // PR #1034 review: `exp` is when the connector stops waiting, never later. A 1.5s window
    // Cashu review: by the time the connector returns, a mint applying `now >= exp` refuses it.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for (_, request) in &seen.deliveries {
        assert!(
            mint_wire::request_expired(request.exp, now),
            "exp {} outlives the wait (now {now})",
            request.exp
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_transport_errors_map_to_their_cdk_class() {
    let (_relay, relay_url) = relay().await;
    let limited = start_mint(&relay_url, Mode::Err(mint_wire::code::RATE_LIMITED)).await;
    let error = connector(&limited, &relay_url, 5_000, 1_000)
        .post_swap(SwapRequest::new(vec![], vec![]))
        .await
        .expect_err("rate limited");
    assert!(matches!(error, Error::HttpError(Some(503), _)), "{error:?}");
    // This copy did not run, but another copy of the same request still could.
    assert!(!error.is_definitive_failure(), "rate_limited is ambiguous");

    let unsupported = start_mint(&relay_url, Mode::Err(mint_wire::code::UNSUPPORTED)).await;
    let error = connector(&unsupported, &relay_url, 5_000, 1_000)
        .get_mint_info()
        .await
        .expect_err("unsupported");
    assert!(error.is_definitive_failure(), "{error:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_all_relays_down_is_a_clean_error() {
    let npub = Keys::generate().public_key().to_bech32().unwrap();
    let c = NostrMintConnector::new(
        &MintUrl::from_str(&format!("nostr://{npub}")).unwrap(),
        vec!["ws://127.0.0.1:1".to_owned()],
    )
    .unwrap()
    .with_timing(
        Duration::from_secs(2),
        Duration::from_millis(500),
        Duration::from_secs(1),
    );
    let started = std::time::Instant::now();
    let (result, observation) = c.call_observed("info", Value::Null).await;
    let error = result.expect_err("no relay");
    assert_eq!(observation.reachability, "relay_unreachable");
    assert!(observation.reply_ms.is_none());
    assert!(
        observation
            .relays
            .values()
            .all(|r| r.acceptance == "unknown")
    );
    assert!(matches!(error, Error::HttpError(None, _)), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_wallet_polls_through_the_connector_instead_of_websocket() {
    // cdk's WebSocket subscription joins `/v1/ws` onto the mint URL and panics on `nostr://`; the
    // factory's wallet must use poll mode, which goes through the connector (NUT-07 checkstate).
    let (_relay, relay_url) = relay().await;
    let mint = start_mint(&relay_url, Mode::Answer).await;
    let store = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
    let wallet = build_wallet_with_relays(
        &mint.url,
        CurrencyUnit::Sat,
        store,
        [7; 64],
        None,
        vec![relay_url.clone()],
    )
    .expect("nostr wallet");
    assert_eq!(wallet.mint_url.to_string(), mint.url);
    let y = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798".to_owned();
    let mut subscription = wallet
        .subscribe(WalletSubscription::ProofState(vec![y]))
        .await
        .expect("subscribe");
    let _ = tokio::time::timeout(Duration::from_secs(8), subscription.recv()).await;
    let seen = mint.seen.lock().unwrap();
    assert!(
        seen.deliveries
            .iter()
            .any(|(_, r)| r.op == mint_wire::op::CHECKSTATE),
        "the subscription polled checkstate over the relay: {:?}",
        seen.deliveries
            .iter()
            .map(|(_, r)| r.op.clone())
            .collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostics_distinguish_signed_errors_versions_and_accepted_silence() {
    let (_relay, url) = relay().await;
    for (mode, expected) in [
        (Mode::WrongVersion, "unsupported_protocol"),
        (Mode::MissingVersion, "invalid_response"),
        (Mode::NonNumericVersion, "invalid_response"),
        (Mode::Malformed, "invalid_response"),
        (Mode::NutError, "nut_error"),
        (Mode::Err("internal"), "internal"),
        (Mode::Err("expired"), "expired"),
        (Mode::Err("rate_limited"), "rate_limited"),
        (Mode::Err("private_named_error"), "unknown_protocol_error"),
        (Mode::Silent, "unanswered"),
    ] {
        let mint = start_mint(&url, mode).await;
        let started = std::time::Instant::now();
        let (result, evidence) = connector(&mint, &url, 1200, 300)
            .call_observed("info", Value::Null)
            .await;
        assert!(result.is_err());
        assert_eq!(evidence.outcome, expected);
        let ignored = matches!(
            mode,
            Mode::WrongVersion | Mode::MissingVersion | Mode::NonNumericVersion | Mode::Malformed
        );
        // Only a usable reply is an answer. Malformed or other-version replies are evidence:
        // the call waits out its window and ends `Timeout`, exactly as before diagnostics.
        assert_eq!(
            evidence.reply_ms.is_some(),
            mode != Mode::Silent && !ignored,
            "{mode:?}"
        );
        assert_eq!(evidence.ignored_reply_ms.is_some(), ignored, "{mode:?}");
        if ignored {
            assert!(
                matches!(result.as_ref().unwrap_err(), Error::Timeout),
                "{mode:?}: {result:?}"
            );
            assert!(started.elapsed() >= Duration::from_millis(1200), "{mode:?}");
            assert_eq!(evidence.reachability, "unusable_reply");
            assert!(
                evidence.message().contains("ignored"),
                "{}",
                evidence.message()
            );
        }
        assert_eq!(evidence.budget_ms, 1200);
        if mode == Mode::Silent {
            assert!(evidence.relays.values().any(|r| r.acceptance == "accepted"));
            assert!(evidence.message().contains("cannot be distinguished"));
        }
        assert!(!result.as_ref().unwrap_err().to_string().contains("secret"));
        assert!(
            !result
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("private_named_error")
        );
        assert!(!format!("{evidence:?}").contains("secret"));
        if matches!(
            mode,
            Mode::WrongVersion | Mode::MissingVersion | Mode::NonNumericVersion | Mode::Malformed
        ) {
            assert!(!result.as_ref().unwrap_err().is_definitive_failure());
        }
        if mode == Mode::NutError {
            assert_eq!(evidence.nut_code, Some(50000));
            assert!(!result.unwrap_err().is_definitive_failure());
        }
        let public = serde_json::to_string(&evidence).unwrap();
        assert!(!public.contains("secret"));
        assert!(!evidence.message().contains("secret"));
    }
}

/// Minimal loopback relay control frames, independent of the builder's policy implementation.
/// Nothing can leave loopback, and raw text must never enter public diagnostics.
async fn control_relay(mode: &'static str) -> (String, tokio::task::JoinHandle<()>) {
    use futures_util::{SinkExt, StreamExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        if mode == "auth_failed" {
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                json!(["AUTH", "loopback-challenge"]).to_string().into(),
            ))
            .await
            .unwrap();
        }
        while let Some(Ok(message)) = ws.next().await {
            let Ok(text) = message.to_text() else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            let frames = match v[0].as_str() {
                Some("REQ") => match mode {
                    "closed" => vec![json!(["CLOSED", v[1], "auth-required: secret\u{001b}[31m"])],
                    "unrelated_closed" => vec![json!(["CLOSED", "unrelated", "secret"])],
                    "notice" => vec![json!(["NOTICE", "secret\u{001b}[31m"])],
                    _ => vec![json!(["EOSE", v[1]])],
                },
                Some("AUTH") => vec![json!(["OK", v[1]["id"], false, "restricted: secret"])],
                Some("EVENT") => match mode {
                    "refused" => vec![json!([
                        "OK",
                        v[1]["id"],
                        false,
                        "blocked: secret\u{001b}[31m"
                    ])],
                    "unrelated_ok" => vec![json!(["OK", EventId::all_zeros().to_hex(), true, ""])],
                    "accepted" | "disconnect" => vec![json!(["OK", v[1]["id"], true, ""])],
                    _ => vec![],
                },
                _ => vec![],
            };
            for frame in frames {
                if ws
                    .send(tokio_tungstenite::tungstenite::Message::Text(
                        frame.to_string().into(),
                    ))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            if mode == "disconnect" && v[0] == "EVENT" {
                let _ = ws.close(None).await;
                return;
            }
        }
    });
    (url, task)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostics_control_frames_require_event_and_subscription_correlation() {
    for mode in [
        "refused",
        "accepted",
        "no_ack",
        "unrelated_ok",
        "closed",
        "unrelated_closed",
        "notice",
        "disconnect",
        "auth_failed",
    ] {
        let (url, task) = control_relay(mode).await;
        let mint = MintUrl::from_str(&format!(
            "nostr://{}",
            Keys::generate().public_key().to_bech32().unwrap()
        ))
        .unwrap();
        let c = NostrMintConnector::new(&mint, vec![url])
            .unwrap()
            .with_timing(
                Duration::from_millis(700),
                Duration::from_secs(2),
                Duration::from_millis(300),
            );
        let (result, obs) = c.call_observed("info", Value::Null).await;
        assert!(result.is_err());
        assert!(
            obs.reply_ms.is_none(),
            "ACK/NOTICE/CLOSED never prove a mint answer: {mode}"
        );
        let r = obs.relays.values().next().unwrap();
        assert_eq!(
            r.acceptance,
            match mode {
                "refused" => "refused",
                "accepted" | "disconnect" => "accepted",
                _ => "unknown",
            },
            "{mode}"
        );
        assert_eq!(
            r.closed,
            mode == "closed",
            "unrelated CLOSED must not poison this subscription"
        );
        assert_eq!(r.notice, mode == "notice");
        if mode == "refused" {
            assert!(
                r.publish_failed,
                "retain the failed pooled publish Output, not only raw OK"
            );
        }
        if mode == "auth_failed" {
            assert_eq!(r.auth, "failed");
        }
        assert!(!serde_json::to_string(&obs).unwrap().contains("secret"));
        assert!(
            !result.unwrap_err().is_definitive_failure(),
            "relay evidence cannot clear money"
        );
        task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostics_summary_uses_the_best_relay_path() {
    // One relay accepted the request with its reply subscription open, another failed AUTH or
    // closed the subscription: the mint stayed silent on a path that could have shown an answer.
    for other in ["auth_failed", "closed", "refused"] {
        let (accepted, a) = control_relay("accepted").await;
        let (worse, b) = control_relay(other).await;
        let mint = MintUrl::from_str(&format!(
            "nostr://{}",
            Keys::generate().public_key().to_bech32().unwrap()
        ))
        .unwrap();
        let c = NostrMintConnector::new(&mint, vec![worse, accepted])
            .unwrap()
            .with_timing(
                Duration::from_millis(1500),
                Duration::from_secs(5),
                Duration::from_millis(500),
            );
        let (result, obs) = c.call_observed("info", Value::Null).await;
        assert!(matches!(result, Err(Error::Timeout)), "{other}: {result:?}");
        assert!(
            obs.relays.values().any(|r| r.acceptance == "accepted"),
            "{other}: {obs:?}"
        );
        assert_eq!(obs.reachability, "unanswered", "{other}: {obs:?}");
        assert!(
            obs.message().contains("Relay accepted the request"),
            "{other}: {}",
            obs.message()
        );
        a.abort();
        b.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostics_reply_wins_while_another_relay_withholds_ack() {
    let (_relay, url) = relay().await;
    let (silent_url, task) = control_relay("no_ack").await;
    let mint = start_mint(&url, Mode::Answer).await;
    let c = NostrMintConnector::new(&mint.url.parse().unwrap(), vec![url, silent_url])
        .unwrap()
        .with_timing(
            Duration::from_secs(3),
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
    let (result, obs) = c.call_observed("info", Value::Null).await;
    assert!(
        result.is_ok(),
        "a held pooled publish cannot hide a real answer"
    );
    assert!(obs.reply_ms.unwrap() < 2000);
    assert_eq!(obs.relays.len(), 2);
    assert!(obs.relays.values().any(|r| r.acceptance == "unknown"));
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_reply_arrives_on_a_sign_in_required_relay() {
    use auth_gated_relay::{AuthRelay, AuthRelayOptions, Counters};
    let relay = AuthRelay::start(AuthRelayOptions::default()).await;
    let mint = start_mint(&relay.url, Mode::Answer).await;
    // The re-send interval is longer than the window: only a live reply can answer this call.
    let (result, obs) = connector(&mint, &relay.url, 4000, 10_000)
        .call_observed("info", Value::Null)
        .await;
    assert!(
        result.is_ok(),
        "{result:?}: the reply subscription went out before sign-in ({:?}, {obs:?})",
        relay.counters
    );
    let r = obs.relays.values().next().unwrap();
    assert!(r.challenged && r.auth == "authenticated", "{obs:?}");
    assert_eq!(
        Counters::get(&relay.counters.dropped_live),
        0,
        "{:?}",
        relay.counters
    );
    // The scenario really happened: the scripted mint's AND the connector's REQ went out before
    // sign-in (review M2). Without this the test would pass on a slow box with or without the fix.
    assert!(
        Counters::get(&relay.counters.pre_auth_reqs) >= 2,
        "{:?}",
        relay.counters
    );
    // After sign-in the REQ went out before the EVENT on the connector's socket (review M3).
    assert_eq!(
        Counters::get(&relay.counters.events_while_deaf),
        0,
        "request published before its reply subscription was re-sent: {:?}",
        relay.counters
    );
    assert!(obs.reply_ms.unwrap() < 2000, "{obs:?}");
}

/// A relay that challenges, rejects the throwaway key's sign-in, but does not REQUIRE sign-in
/// still carries the request and the reply: a failed sign-in alone must never end the call
/// (review M1; the challenge on the first round trip is the realistic case).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_optional_sign_in_rejected_still_answers() {
    use auth_gated_relay::{AuthRelay, AuthRelayOptions};
    for delay_ms in [0, 1, 5] {
        let relay = AuthRelay::start(AuthRelayOptions {
            refuse_auth: true,
            gate: false,
            challenge_delay: Duration::from_millis(delay_ms),
            ..Default::default()
        })
        .await;
        let mint = start_mint(&relay.url, Mode::Answer).await;
        for _ in 0..5 {
            let (result, obs) = connector(&mint, &relay.url, 4000, 10_000)
                .call_observed("info", Value::Null)
                .await;
            assert!(result.is_ok(), "delay {delay_ms} ms: {result:?} {obs:?}");
        }
    }
}

/// One relay requires sign-in and refuses it; another is open and carries the mint. The call
/// must succeed over the open relay (review M1).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_refusing_relay_beside_an_open_one_still_answers() {
    use auth_gated_relay::{AuthRelay, AuthRelayOptions};
    let refusing = AuthRelay::start(AuthRelayOptions {
        refuse_auth: true,
        challenge_delay: Duration::ZERO,
        ..Default::default()
    })
    .await;
    let open = AuthRelay::start(AuthRelayOptions {
        challenge: false,
        ..Default::default()
    })
    .await;
    let mint = start_mint(&open.url, Mode::Answer).await;
    for _ in 0..5 {
        let c = NostrMintConnector::new(
            &MintUrl::from_str(&mint.url).unwrap(),
            vec![refusing.url.clone(), open.url.clone()],
        )
        .unwrap()
        .with_timing(
            Duration::from_secs(4),
            Duration::from_secs(10),
            Duration::from_secs(3),
        );
        let (result, obs) = c.call_observed("info", Value::Null).await;
        assert!(result.is_ok(), "{result:?} {obs:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_refused_sign_in_is_an_auth_error_not_a_timeout() {
    use auth_gated_relay::{AuthRelay, AuthRelayOptions};
    let relay = AuthRelay::start(AuthRelayOptions {
        refuse_auth: true,
        ..Default::default()
    })
    .await;
    let npub = Keys::generate().public_key().to_bech32().unwrap();
    let c = NostrMintConnector::new(
        &MintUrl::from_str(&format!("nostr://{npub}")).unwrap(),
        vec![relay.url.clone()],
    )
    .unwrap()
    .with_timing(
        Duration::from_secs(10),
        Duration::from_secs(5),
        Duration::from_secs(3),
    );
    let started = std::time::Instant::now();
    let (result, obs) = c.call_observed("info", Value::Null).await;
    let error = result.expect_err("refused sign-in");
    assert!(!matches!(error, Error::Timeout), "{error:?}");
    assert!(error.to_string().contains("sign-in"), "{error}");
    assert!(!error.is_definitive_failure(), "{error:?}");
    assert_eq!(obs.reachability, "auth_failed", "{obs:?}");
    assert!(
        obs.relays.values().all(|r| r.acceptance != "accepted"),
        "the relay accepted nothing: {obs:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(3), "failed fast");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_open_relay_adds_no_wait() {
    use auth_gated_relay::{AuthRelay, AuthRelayOptions};
    let relay = AuthRelay::start(AuthRelayOptions {
        challenge: false,
        ..Default::default()
    })
    .await;
    let mint = start_mint(&relay.url, Mode::Answer).await;
    let (result, obs) = connector(&mint, &relay.url, 4000, 10_000)
        .call_observed("info", Value::Null)
        .await;
    assert!(result.is_ok(), "{result:?} {obs:?}");
    // No sign-in grace: on the connector's own socket the request goes out right after its
    // reply subscription (#1156 review N2; a 300 ms wait broke 5 trade tests in round 1).
    let gaps = relay.counters.req_to_first_event.lock().unwrap().clone();
    let request_gaps: Vec<_> = gaps
        .iter()
        .filter(|(kind, _)| *kind == u64::from(maxplayer_core::mint_wire::REQUEST_KIND))
        .collect();
    assert_eq!(request_gaps.len(), 1, "{gaps:?}");
    assert!(
        request_gaps[0].1 < Duration::from_millis(150),
        "request published {:?} after its REQ: a wait crept in",
        request_gaps[0].1
    );
    // One scheduled send.
    assert_eq!(obs.attempts, 1, "{obs:?}");
    assert_eq!(obs.wire_sends, Some(1), "{obs:?}");
    // Backstop only.
    assert!(obs.reply_ms.unwrap() < 1000, "{obs:?}");
    assert!(
        obs.relays
            .values()
            .all(|r| !r.challenged && r.auth == "unknown")
    );
}

/// Email signup option C (Bob, 2026-10-22): once relay.maxplayer.ai only lets registered keys sign
/// in, a wallet request must be signed, and the sign-in made, with the home's registered key. The
/// registered identity gets its answer; a throwaway key is refused at sign-in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_identity_signs_in_on_a_members_only_relay() {
    use auth_gated_relay::{AuthRelay, AuthRelayOptions};
    let registered = Keys::generate();
    let mint_keys = Keys::generate();
    let relay = AuthRelay::start(AuthRelayOptions {
        members: Some([registered.public_key(), mint_keys.public_key()]),
        ..Default::default()
    })
    .await;
    let mint = start_mint_as(&relay.url, Mode::Answer, mint_keys).await;
    let url = MintUrl::from_str(&mint.url).unwrap();
    let call = |identity: Option<Keys>| {
        let c = NostrMintConnector::new(&url, vec![relay.url.clone()])
            .unwrap()
            .with_timing(
                Duration::from_secs(4),
                Duration::from_secs(10),
                Duration::from_secs(3),
            );
        let c = match identity {
            Some(keys) => c.with_identity(keys),
            None => c,
        };
        async move { c.call_observed("info", Value::Null).await }
    };

    let (result, obs) = call(Some(registered.clone())).await;
    assert!(
        result.is_ok(),
        "registered key gets its answer: {result:?} {obs:?}"
    );
    assert!(
        obs.relays.values().all(|r| r.auth == "authenticated"),
        "{obs:?}"
    );

    let (result, obs) = call(None).await;
    let error = result.expect_err("a throwaway key is not a member");
    assert!(!error.is_definitive_failure(), "{error:?}");
    assert_eq!(obs.reachability, "auth_failed", "{obs:?}");
}

/// The request event itself is authored by the identity, so the mint sees (and replies to) it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_identity_authors_the_request() {
    let (_relay, relay_url) = relay().await;
    let mint = start_mint(&relay_url, Mode::Answer).await;
    let registered = Keys::generate();
    let c = connector(&mint, &relay_url, 4000, 10_000).with_identity(registered.clone());
    let (result, obs) = c.call_observed("info", Value::Null).await;
    assert!(result.is_ok(), "{result:?} {obs:?}");
    let authors = mint.seen.lock().unwrap().authors.clone();
    assert!(!authors.is_empty());
    assert!(
        authors.iter().all(|a| *a == registered.public_key()),
        "{authors:?}"
    );
    // Without an identity, every request comes from a different throwaway key.
    let plain = connector(&mint, &relay_url, 4000, 10_000);
    plain.call_observed("info", Value::Null).await.0.unwrap();
    plain.call_observed("info", Value::Null).await.0.unwrap();
    let authors = mint.seen.lock().unwrap().authors.clone();
    let tail = &authors[authors.len() - 2..];
    assert!(
        tail[0] != tail[1] && !tail.contains(&registered.public_key()),
        "{authors:?}"
    );
}

/// A relay that accepts TCP and never completes the WebSocket handshake (a hung or filtered relay).
async fn black_hole() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    url
}

/// Field report 2026-11-16: one mint relay never connected, and every request waited the full
/// connect timeout for it (5.3 s per request; a maker's lock missed its 60 s deadline). The request
/// now goes out as soon as ONE relay is connected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_an_unreachable_relay_does_not_delay_the_request() {
    let (_relay, relay_url) = relay().await;
    let mint = start_mint(&relay_url, Mode::Answer).await;
    let dead = black_hole().await;
    let c = NostrMintConnector::new(
        &MintUrl::from_str(&mint.url).unwrap(),
        vec![dead.clone(), relay_url.clone()],
    )
    .unwrap()
    .with_timing(
        Duration::from_secs(10),
        Duration::from_secs(10),
        Duration::from_secs(3),
    );
    for _ in 0..2 {
        let started = std::time::Instant::now();
        let (result, obs) = c.call_observed("info", Value::Null).await;
        assert!(result.is_ok(), "{result:?} {obs:?}");
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "waited {:?} for the unreachable relay: {obs:?}",
            started.elapsed()
        );
        assert!(
            !obs.relays[dead.trim_end_matches('/')].ever_connected,
            "{obs:?}"
        );
    }
}

fn members_relay(registered: &Keys, mint: &Keys) -> auth_gated_relay::AuthRelayOptions {
    auth_gated_relay::AuthRelayOptions {
        members: Some([registered.public_key(), mint.public_key()]),
        ..Default::default()
    }
}

/// With persistent connections, every request (and every connector built the same way) reuses one
/// signed-in connection instead of opening and signing in per request. Without them, as before,
/// each request opens its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_persistent_connection_is_opened_and_signed_in_once() {
    use auth_gated_relay::{AuthRelay, Counters};
    let registered = Keys::generate();
    let mint_keys = Keys::generate();
    let relay = AuthRelay::start(members_relay(&registered, &mint_keys)).await;
    let mint = start_mint_as(&relay.url, Mode::Answer, mint_keys).await;
    let opened = || Counters::get(&relay.counters.connections);
    let signed_in = || Counters::get(&relay.counters.auths);
    let (connections, auths) = (opened(), signed_in());
    let persistent = || {
        connector(&mint, &relay.url, 8000, 10_000)
            .with_identity(registered.clone())
            .with_persistent_connections()
    };
    let c = persistent();
    for n in 0..3 {
        let (result, obs) = c.call_observed("info", Value::Null).await;
        assert!(result.is_ok(), "request {n}: {result:?} {obs:?}");
    }
    let (result, obs) = persistent().call_observed("info", Value::Null).await;
    assert!(result.is_ok(), "{result:?} {obs:?}");
    assert_eq!(opened() - connections, 1, "{:?}", relay.counters);
    assert_eq!(signed_in() - auths, 1, "{:?}", relay.counters);
    // A reused connection asks nothing of the relay first: the reply is the mint's latency only.
    let started = std::time::Instant::now();
    c.call_observed("info", Value::Null).await.0.unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );

    let plain = connector(&mint, &relay.url, 8000, 10_000).with_identity(registered.clone());
    plain.call_observed("info", Value::Null).await.0.unwrap();
    plain.call_observed("info", Value::Null).await.0.unwrap();
    assert_eq!(opened() - connections, 3, "{:?}", relay.counters);
}

/// A shared connection whose sockets all dropped is replaced at once on the next request, instead
/// of waiting out the SDK's reconnect backoff (10 s and more). A fresh mint process answers right
/// after the drop, so only the client's own reconnect can delay the request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_persistent_connection_recovers_from_a_drop_without_backoff() {
    use auth_gated_relay::{AuthRelay, Counters};
    let registered = Keys::generate();
    let mint_keys = Keys::generate();
    let relay = AuthRelay::start(members_relay(&registered, &mint_keys)).await;
    let mint = start_mint_as(&relay.url, Mode::Answer, mint_keys.clone()).await;
    let c = connector(&mint, &relay.url, 8000, 10_000)
        .with_identity(registered)
        .with_persistent_connections();
    c.call_observed("info", Value::Null).await.0.unwrap();
    relay.drop_connections();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The restarted mint is connected and signed in, with its subscription re-sent.
    let _restarted = start_mint_as(&relay.url, Mode::Answer, mint_keys).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while Counters::get(&relay.counters.deaf) != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{:?}",
            relay.counters
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let connections = Counters::get(&relay.counters.connections);
    let started = std::time::Instant::now();
    let (result, obs) = c.call_observed("info", Value::Null).await;
    assert!(result.is_ok(), "{result:?} {obs:?}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "waited {:?} after a drop: {obs:?}",
        started.elapsed()
    );
    assert_eq!(
        Counters::get(&relay.counters.connections),
        connections + 1,
        "one fresh connection, opened at once: {:?}",
        relay.counters
    );
}

/// The shared connection belongs to one tokio runtime: a later runtime (the payment worker builds
/// its own) never reuses a client whose tasks died with an earlier one.
#[test]
fn nostr_mint_persistent_connection_is_per_runtime() {
    let main = tokio::runtime::Runtime::new().unwrap();
    let registered = Keys::generate();
    let (_relay, mint, c) = main.block_on(async {
        let (relay, relay_url) = relay().await;
        let mint = start_mint(&relay_url, Mode::Answer).await;
        let c = connector(&mint, &relay_url, 8000, 10_000)
            .with_identity(registered)
            .with_persistent_connections();
        (relay, mint, c)
    });
    for n in 0..3 {
        let worker = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (result, obs) = worker.block_on(c.call_observed("info", Value::Null));
        assert!(result.is_ok(), "runtime {n}: {result:?} {obs:?}");
        drop(worker);
    }
    drop(mint);
}

fn shared(mint_url: &str, relays: &[String], keys: &Keys, window_ms: u64) -> NostrMintConnector {
    NostrMintConnector::new(&MintUrl::from_str(mint_url).unwrap(), relays.to_vec())
        .unwrap()
        .with_timing(
            Duration::from_millis(window_ms),
            // Longer than any window: only a live REQ+EVENT on a (re)connect or sign-in answers.
            Duration::from_secs(60),
            Duration::from_secs(3),
        )
        .with_identity(keys.clone())
        .with_persistent_connections()
}

fn silent_mint_url() -> String {
    format!(
        "nostr://{}",
        Keys::generate().public_key().to_bech32().unwrap()
    )
}

/// Wait until `value()` is `want`, or fail with `context`.
async fn eventually(value: impl Fn() -> usize, want: usize, context: impl Fn() -> String) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while value() != want {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{} != {want}: {}",
            value(),
            context()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Review r1 H1-H3. The shared connection stays up on an open relay (no mint there) while the
/// sign-in-required relay the mint listens on drops; the SDK reconnects it ~10 s later.
/// - H2: a request made while that relay is down is never queued for it, so nothing reaches it
///   when it comes back, after the request returned and maybe after its `exp`.
/// - H1: a request started while it is down gets its subscription and request out as soon as it
///   reconnects (and again after sign-in), and is answered without any re-send.
/// - H3: on the reconnected socket the next request is answered at once, never on a deaf
///   subscription.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_persistent_connection_survives_its_mint_relay_reconnecting() {
    use auth_gated_relay::{AuthRelay, Counters};
    let registered = Keys::generate();
    let mint_keys = Keys::generate();
    let (_open, open_url) = relay().await;
    let gated = AuthRelay::start(members_relay(&registered, &mint_keys)).await;
    let mint = start_mint_as(&gated.url, Mode::Answer, mint_keys.clone()).await;
    let relays = vec![open_url.clone(), gated.url.clone()];
    let gated_key = gated.url.trim_end_matches('/').to_owned();
    let c = shared(&mint.url, &relays, &registered, 25_000);
    c.call_observed("info", Value::Null).await.0.unwrap();

    // The mint restarts: the old one is stopped, not left to reconnect (~10 s) beside the new one.
    // Left running, its fresh subscription is pre-sign-in for a moment, and a request fanned out
    // to it then counts in `dropped_live` below though the client under test lost nothing (CI showed
    // `dropped_live: 1`; an instrumented local run traced it to a request event, which only mints
    // subscribe to).
    mint.client.shutdown().await;
    gated.drop_connections();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _restarted = start_mint_as(&gated.url, Mode::Answer, mint_keys).await;
    eventually(
        || Counters::get(&gated.counters.deaf),
        0,
        || format!("{:?}", gated.counters),
    )
    .await;

    // H2.
    let silent = shared(&silent_mint_url(), &relays, &registered, 1500);
    let (result, obs) = silent.call_observed("info", Value::Null).await;
    assert!(matches!(result, Err(Error::Timeout)), "{result:?} {obs:?}");
    assert!(
        !obs.relays[&gated_key].ever_connected,
        "the mint relay was down during this request: {obs:?}"
    );
    let late = obs.request_event.clone().unwrap();

    // H1.
    let (result, obs) = c.call_observed("info", Value::Null).await;
    assert!(result.is_ok(), "{result:?} {obs:?} {:?}", gated.counters);
    assert_eq!(obs.attempts, 1, "answered without a re-send: {obs:?}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !gated.counters.client_events.lock().unwrap().contains(&late),
        "a request sent while the relay was down reached it after returning: {:?}",
        gated.counters
    );

    // H3.
    let started = std::time::Instant::now();
    let (result, obs) = c.call_observed("info", Value::Null).await;
    assert!(result.is_ok(), "{result:?} {obs:?}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?} {obs:?}",
        started.elapsed()
    );
    assert_eq!(
        Counters::get(&gated.counters.events_while_deaf),
        0,
        "{:?}",
        gated.counters
    );
    assert_eq!(
        Counters::get(&gated.counters.dropped_live),
        0,
        "{:?}",
        gated.counters
    );
}

/// Review r1 H4 and L2. Concurrent first requests share one connection and one sign-in; every
/// request closes its reply subscription on the shared connection, also when its caller gives up
/// on it mid-wait (an outer timeout drops the future).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nostr_mint_persistent_connection_closes_every_request_subscription() {
    use auth_gated_relay::{AuthRelay, Counters};
    let registered = Keys::generate();
    let mint_keys = Keys::generate();
    let relay = AuthRelay::start(members_relay(&registered, &mint_keys)).await;
    let mint = start_mint_as(&relay.url, Mode::Answer, mint_keys).await;
    let relays = vec![relay.url.clone()];
    // The mint's own subscription.
    eventually(
        || Counters::get(&relay.counters.open_subs),
        1,
        || format!("{:?}", relay.counters),
    )
    .await;
    let (connections, auths) = (
        Counters::get(&relay.counters.connections),
        Counters::get(&relay.counters.auths),
    );

    let c = shared(&mint.url, &relays, &registered, 8000);
    let calls: Vec<_> = (0..8)
        .map(|_| {
            let c = c.clone();
            tokio::spawn(async move { c.call_observed("info", Value::Null).await })
        })
        .collect();
    for call in calls {
        let (result, obs) = call.await.unwrap();
        assert!(result.is_ok(), "{result:?} {obs:?}");
    }
    assert_eq!(
        Counters::get(&relay.counters.connections) - connections,
        1,
        "{:?}",
        relay.counters
    );
    assert_eq!(
        Counters::get(&relay.counters.auths) - auths,
        1,
        "{:?}",
        relay.counters
    );
    eventually(
        || Counters::get(&relay.counters.open_subs),
        1,
        || format!("{:?}", relay.counters),
    )
    .await;

    let silent = shared(&silent_mint_url(), &relays, &registered, 10_000);
    for _ in 0..20 {
        let given_up = tokio::time::timeout(
            Duration::from_millis(300),
            silent.call_observed("info", Value::Null),
        )
        .await;
        assert!(given_up.is_err(), "the silent mint answered");
    }
    eventually(
        || Counters::get(&relay.counters.open_subs),
        1,
        || {
            format!(
                "cancelled requests left subscriptions open: {:?}",
                relay.counters
            )
        },
    )
    .await;
    let (result, obs) = c.call_observed("info", Value::Null).await;
    assert!(result.is_ok(), "{result:?} {obs:?}");
    assert_eq!(
        Counters::get(&relay.counters.connections) - connections,
        1,
        "{:?}",
        relay.counters
    );
}

/// Review r1 M1. A relay that refuses sign-in and keeps the socket open fails EVERY request fast
/// as a sign-in error on a shared connection, not only the first: later requests see the
/// refusal from the connection's state, since no new notification will report it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nostr_mint_persistent_refused_sign_in_fails_every_request_fast() {
    use auth_gated_relay::{AuthRelay, AuthRelayOptions};
    let relay = AuthRelay::start(AuthRelayOptions {
        refuse_auth: true,
        ..Default::default()
    })
    .await;
    let c = shared(
        &silent_mint_url(),
        std::slice::from_ref(&relay.url),
        &Keys::generate(),
        10_000,
    );
    for n in 0..3 {
        let started = std::time::Instant::now();
        let (result, obs) = c.call_observed("info", Value::Null).await;
        let error = result.expect_err("refused sign-in");
        assert!(!matches!(error, Error::Timeout), "request {n}: {error:?}");
        assert!(
            error.to_string().contains("sign-in"),
            "request {n}: {error}"
        );
        assert!(!error.is_definitive_failure(), "{error:?}");
        assert_eq!(obs.reachability, "auth_failed", "request {n}: {obs:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "request {n} took {:?}: {obs:?}",
            started.elapsed()
        );
    }
}

/// Review r1 L3: an unusable relay URL is refused up front instead of being skipped silently.
#[test]
fn nostr_mint_invalid_relay_url_is_refused() {
    let npub = Keys::generate().public_key().to_bech32().unwrap();
    let error = NostrMintConnector::new(
        &MintUrl::from_str(&format!("nostr://{npub}")).unwrap(),
        vec!["wss://relay.example".into(), "not a relay".into()],
    )
    .expect_err("invalid relay url");
    assert!(error.to_string().contains("not a relay"), "{error}");
}
