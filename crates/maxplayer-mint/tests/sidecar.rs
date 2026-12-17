//! The real sidecar over an in-process relay (spec §5 "Required tests", mint side).
//!
//! Wallet tests drive it with the real cdk wallet and the stage-1 `NostrMintConnector`. Raw tests
//! publish hand-built request events, so they can re-send the exact same event (the connector's
//! lost-reply path), reuse an id, or send what a wallet never would.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cdk::Amount;
use cdk::Mint;
use cdk::amount::{FeeAndAmounts, SplitTarget};
use cdk::dhke::construct_proofs;
use cdk::mint_url::MintUrl;
use cdk::nuts::{CurrencyUnit, Id, PreMintSecrets, Proofs, State, SwapRequest, Token};
use cdk::util::unix_time;
use cdk::wallet::{ReceiveOptions, SendOptions, Wallet};
use maxplayer_core::mint_wire::{
    ErrorBody, ErrorCode, Outcome, REQUEST_KIND, RESPONSE_KIND, Request, Response, code, op,
};
use maxplayer_core::nostr_mint::build_wallet_with_relays;
use maxplayer_mint::home::{MintHome, mint_url};
use maxplayer_mint::replay::{self, Record};
use maxplayer_mint::{backend, issue, server};
use nostr_relay_builder::prelude::{LocalRelay, RelayBuilder};
use nostr_sdk::nips::nip44::{self, Version};
use nostr_sdk::prelude::{
    Client, Event, EventBuilder, Filter, Keys, Kind, PublicKey, RelayPoolNotification, Tag,
    Timestamp,
};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------------------------

struct Harness {
    _relays: Vec<LocalRelay>,
    relay_urls: Vec<String>,
    mint: Mint,
    keys: Keys,
    url: String,
    seed: [u8; 64],
    db: PathBuf,
    rate_limit: u32,
    task: JoinHandle<()>,
    _dir: tempfile::TempDir,
}

fn seed() -> [u8; 64] {
    let mut seed = [0u8; 64];
    getrandom::fill(&mut seed).unwrap();
    seed
}

async fn start_server(
    mint: Mint,
    keys: Keys,
    relays: &[String],
    rate_limit: u32,
) -> JoinHandle<()> {
    let server = server::Server::connect(mint, keys, relays, rate_limit)
        .await
        .expect("server connect");
    tokio::spawn(async move {
        let _ = server.serve().await;
    })
}

async fn harness(relays: usize, rate_limit: u32) -> Harness {
    let mut local = Vec::new();
    let mut relay_urls = Vec::new();
    for _ in 0..relays {
        let relay = LocalRelay::new(RelayBuilder::default());
        relay.run().await.expect("relay run");
        relay_urls.push(relay.url().await.to_string());
        local.push(relay);
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("mint.sqlite");
    let keys = Keys::generate();
    let url = mint_url(&keys).unwrap();
    let seed = seed();
    let mint = backend::open(&db, &seed, &url).await.expect("open mint");
    let task = start_server(mint.clone(), keys.clone(), &relay_urls, rate_limit).await;
    Harness {
        _relays: local,
        relay_urls,
        mint,
        keys,
        url,
        seed,
        db,
        rate_limit,
        task,
        _dir: dir,
    }
}

impl Harness {
    /// Kill the listener and the mint, then start both again from the same `mint.sqlite`. Returns
    /// once the new listener answers (see [`Harness::serving`]).
    async fn restart(&mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
        self.mint.stop().await.unwrap();
        self.mint = backend::open(&self.db, &self.seed, &self.url)
            .await
            .expect("reopen mint");
        self.task = start_server(
            self.mint.clone(),
            self.keys.clone(),
            &self.relay_urls,
            self.rate_limit,
        )
        .await;
        self.serving().await;
    }

    /// Wait until the listener answers an `info` request. Requests are ephemeral (kind 23410), so
    /// the relay stores none of them: one sent before the relay has registered the listener's new
    /// subscription reaches nobody, and a test's re-send right after `restart` was lost that way
    /// (#1090). A reply to a probe sent after the restart proves the subscription is live. Each
    /// probe takes one rate-limit token.
    async fn serving(&self) {
        let mut probe = self.raw().await;
        let deadline = Instant::now() + Duration::from_secs(30);
        for attempt in 0u32.. {
            let (_, event) = probe.request(
                &format!("serving-probe-{attempt}"),
                op::INFO,
                Value::Null,
                exp(),
            );
            probe.send(&event).await;
            let wait = Duration::from_millis(250 * u64::from(attempt.min(7) + 1));
            if !probe.replies(&event, 1, wait).await.is_empty() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the restarted listener never answered an info request"
            );
        }
    }

    async fn wallet(&self) -> Wallet {
        let db = cdk_sqlite::wallet::memory::empty().await.unwrap();
        build_wallet_with_relays(
            &self.url,
            CurrencyUnit::Sat,
            Arc::new(db),
            seed(),
            None,
            self.relay_urls.clone(),
        )
        .unwrap()
    }

    async fn raw(&self) -> Raw {
        Raw::new(&self.relay_urls, self.keys.public_key()).await
    }
}

fn active_keyset(mint: &Mint) -> Id {
    backend::active_keyset(mint).unwrap()
}

fn premint(id: Id, amount: u64) -> PreMintSecrets {
    let amounts: Vec<u64> = (0..32).map(|i| 1u64 << i).collect();
    PreMintSecrets::random(
        id,
        Amount::from(amount),
        &SplitTarget::default(),
        &FeeAndAmounts::from((0, amounts)),
    )
    .unwrap()
}

/// Proofs signed directly by the mint (test funding; `issue` is its own test).
async fn fund(mint: &Mint, amount: u64) -> Proofs {
    let id = active_keyset(mint);
    let keys = mint.keyset(&id).unwrap().keys;
    let pre = premint(id, amount);
    let signatures = mint.blind_sign(pre.blinded_messages()).await.unwrap();
    construct_proofs(signatures, pre.rs(), pre.secrets(), &keys).unwrap()
}

async fn swap_request(mint: &Mint, amount: u64) -> SwapRequest {
    let inputs = fund(mint, amount).await;
    SwapRequest::new(
        inputs,
        premint(active_keyset(mint), amount).blinded_messages(),
    )
}

// ---------------------------------------------------------------------------------------------
// Raw client
// ---------------------------------------------------------------------------------------------

struct Raw {
    keys: Keys,
    mint_pk: PublicKey,
    client: Client,
    notifications: tokio::sync::broadcast::Receiver<RelayPoolNotification>,
}

impl Raw {
    async fn new(relays: &[String], mint_pk: PublicKey) -> Self {
        let keys = Keys::generate();
        let client = Client::new(keys.clone());
        for relay in relays {
            client.add_relay(relay.as_str()).await.unwrap();
        }
        client.connect().await;
        client.wait_for_connection(WAIT).await;
        let notifications = client.notifications();
        client
            .subscribe(
                Filter::new()
                    .kind(Kind::Custom(RESPONSE_KIND))
                    .pubkey(keys.public_key())
                    .since(Timestamp::now() - Duration::from_secs(10)),
                None,
            )
            .await
            .unwrap();
        Self {
            keys,
            mint_pk,
            client,
            notifications,
        }
    }

    fn sealed(&self, plain: &str, to: &PublicKey, p_tag: &PublicKey) -> Event {
        let content = nip44::encrypt(self.keys.secret_key(), to, plain, Version::V2).unwrap();
        EventBuilder::new(Kind::Custom(REQUEST_KIND), content)
            .tag(Tag::public_key(*p_tag))
            .sign_with_keys(&self.keys)
            .unwrap()
    }

    fn event(&self, plain: &str) -> Event {
        self.sealed(plain, &self.mint_pk, &self.mint_pk)
    }

    fn request(&self, id: &str, operation: &str, body: Value, exp: u64) -> (Request, Event) {
        let request = Request {
            v: 1,
            id: id.to_owned(),
            op: operation.to_owned(),
            body,
            exp,
        };
        let event = self.event(&serde_json::to_string(&request).unwrap());
        (request, event)
    }

    async fn send(&self, event: &Event) {
        let _ = self.client.send_event(event).await;
    }

    /// Up to `want` replies to `event`, waiting at most `wait`.
    async fn replies(&mut self, event: &Event, want: usize, wait: Duration) -> Vec<Response> {
        let deadline = Instant::now() + wait;
        let mut out = Vec::new();
        while out.len() < want {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match tokio::time::timeout(left, self.notifications.recv()).await {
                Err(_) => break,
                Ok(Ok(RelayPoolNotification::Event { event: reply, .. })) => {
                    if reply.kind != Kind::Custom(RESPONSE_KIND)
                        || reply.pubkey != self.mint_pk
                        || !reply.tags.event_ids().any(|id| *id == event.id)
                    {
                        continue;
                    }
                    let plain =
                        nip44::decrypt(self.keys.secret_key(), &self.mint_pk, &reply.content)
                            .unwrap();
                    out.push(serde_json::from_str(&plain).unwrap());
                }
                Ok(_) => continue,
            }
        }
        out
    }

    /// One reply for each of `events`, which may all be in flight at once.
    async fn collect(&mut self, events: &[Event], wait: Duration) -> HashMap<String, Response> {
        let wanted: Vec<_> = events.iter().map(|e| e.id).collect();
        let deadline = Instant::now() + wait;
        let mut out = HashMap::new();
        while out.len() < events.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match tokio::time::timeout(left, self.notifications.recv()).await {
                Err(_) => break,
                Ok(Ok(RelayPoolNotification::Event { event: reply, .. })) => {
                    if reply.kind != Kind::Custom(RESPONSE_KIND) || reply.pubkey != self.mint_pk {
                        continue;
                    }
                    let Some(to) = reply.tags.event_ids().find(|id| wanted.contains(id)) else {
                        continue;
                    };
                    let plain =
                        nip44::decrypt(self.keys.secret_key(), &self.mint_pk, &reply.content)
                            .unwrap();
                    out.insert(to.to_hex(), serde_json::from_str(&plain).unwrap());
                }
                Ok(_) => continue,
            }
        }
        out
    }

    async fn call(&mut self, event: &Event) -> Response {
        self.send(event).await;
        let mut replies = self.replies(event, 1, WAIT).await;
        assert_eq!(replies.len(), 1, "expected one reply");
        replies.remove(0)
    }
}

fn ok(response: &Response) -> &Value {
    match &response.outcome {
        Outcome::Ok(value) => value,
        Outcome::Err(error) => panic!("expected ok, got {error:?}"),
    }
}

fn named(response: &Response) -> String {
    match &response.outcome {
        Outcome::Err(ErrorBody {
            code: ErrorCode::Named(name),
            ..
        }) => name.clone(),
        other => panic!("expected a named error, got {other:?}"),
    }
}

fn detail(response: &Response) -> &str {
    match &response.outcome {
        Outcome::Err(error) => &error.detail,
        Outcome::Ok(value) => panic!("expected an error, got {value}"),
    }
}

fn exp() -> u64 {
    unix_time() + 60
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

/// Real cdk wallets over the stage-1 connector: receive, send, and two holders spending the
/// same proofs (one wins).
#[tokio::test(flavor = "multi_thread")]
async fn wallets_receive_send_and_double_spend_one_wins() {
    let h = harness(1, 20).await;
    let proofs = fund(&h.mint, 100).await;
    let token = Token::new(
        MintUrl::from_str(&h.url).unwrap(),
        proofs,
        None,
        CurrencyUnit::Sat,
    )
    .to_string();

    let a = h.wallet().await;
    assert_eq!(
        a.receive(&token, ReceiveOptions::default()).await.unwrap(),
        Amount::from(100)
    );
    let second = h.wallet().await;
    assert!(
        second
            .receive(&token, ReceiveOptions::default())
            .await
            .is_err(),
        "the same proofs must not be spent twice"
    );
    assert_eq!(second.total_balance().await.unwrap(), Amount::ZERO);

    let sent = a
        .prepare_send(Amount::from(30), SendOptions::default())
        .await
        .unwrap()
        .confirm(None)
        .await
        .unwrap();
    let b = h.wallet().await;
    assert_eq!(
        b.receive(&sent.to_string(), ReceiveOptions::default())
            .await
            .unwrap(),
        Amount::from(30)
    );
    assert_eq!(a.total_balance().await.unwrap(), Amount::from(70));
}

/// One request delivered by two relays, then re-sent: every reply is the first execution's.
#[tokio::test(flavor = "multi_thread")]
async fn duplicates_across_relays_execute_once() {
    let h = harness(2, 20).await;
    let mut raw = h.raw().await;
    let swap = swap_request(&h.mint, 64).await;
    let (_, event) = raw.request("dup-1", op::SWAP, json!(swap), exp());

    raw.send(&event).await;
    let first = raw.replies(&event, 2, WAIT).await;
    assert_eq!(first.len(), 2, "one reply per delivering relay");
    raw.send(&event).await;
    let again = raw.replies(&event, 2, WAIT).await;
    assert_eq!(again.len(), 2);
    for reply in first.iter().chain(&again) {
        assert_eq!(ok(reply), ok(&first[0]), "a duplicate re-executed");
    }
}

/// The wallet never sees the first reply and re-sends the same event after `exp`: it gets the
/// original reply, not `expired`.
#[tokio::test(flavor = "multi_thread")]
async fn lost_reply_is_replayed_even_after_exp() {
    let h = harness(1, 20).await;
    let mut raw = h.raw().await;
    let swap = swap_request(&h.mint, 21).await;
    let (_, event) = raw.request("lost-1", op::SWAP, json!(swap), unix_time() + 3);
    let first = raw.call(&event).await; // "lost"
    ok(&first);
    tokio::time::sleep(Duration::from_secs(4)).await;
    let replay = raw.call(&event).await;
    assert_eq!(replay, first);
}

/// A request first seen after `exp` is refused and not executed.
#[tokio::test(flavor = "multi_thread")]
async fn first_seen_after_exp_is_refused_without_executing() {
    let h = harness(1, 20).await;
    let mut raw = h.raw().await;
    let swap = swap_request(&h.mint, 8).await;
    let (_, stale) = raw.request("stale-1", op::SWAP, json!(swap), unix_time() - 1);
    assert_eq!(named(&raw.call(&stale).await), code::EXPIRED);
    // Not executed: the same swap under a fresh id still succeeds.
    let (_, fresh) = raw.request("stale-2", op::SWAP, json!(swap), exp());
    ok(&raw.call(&fresh).await);
}

/// Same (client, id) with different content never executes.
#[tokio::test(flavor = "multi_thread")]
async fn reused_id_with_different_content_is_refused() {
    let h = harness(1, 20).await;
    let mut raw = h.raw().await;
    let swap = swap_request(&h.mint, 5).await;
    let (_, first) = raw.request("reuse-1", op::SWAP, json!(swap), exp());
    ok(&raw.call(&first).await);
    let other = swap_request(&h.mint, 5).await;
    let (_, second) = raw.request("reuse-1", op::SWAP, json!(other), exp());
    assert_eq!(named(&raw.call(&second).await), code::INTERNAL);
    // ...and `other` was not executed.
    let (_, third) = raw.request("reuse-2", op::SWAP, json!(other), exp());
    ok(&raw.call(&third).await);
}

/// Mint killed after cdk committed the swap but before the reply was recorded: the re-send is
/// answered from committed state with the very same signatures.
#[tokio::test(flavor = "multi_thread")]
async fn killed_after_commit_is_answered_from_committed_state() {
    let h = harness(1, 20).await;
    let mut raw = h.raw().await;
    let swap = swap_request(&h.mint, 13).await;
    let (request, event) = raw.request("crash-1", op::SWAP, json!(swap), exp());
    let key = replay::key(&raw.keys.public_key(), &request.id);
    let executing = Record::Executing {
        event_id: event.id.to_hex(),
        digest: replay::digest(&request).unwrap(),
    };
    replay::write(&h.mint, &key, &executing).await.unwrap();
    let committed = h.mint.process_swap_request(swap).await.unwrap();

    let reply = raw.call(&event).await;
    assert_eq!(ok(&reply), &json!(committed));
    assert_eq!(raw.call(&event).await, reply, "now recorded");
}

/// Mint killed after recording `executing` but before cdk committed: the re-send executes it.
#[tokio::test(flavor = "multi_thread")]
async fn killed_before_commit_executes_on_resend() {
    let h = harness(1, 20).await;
    let mut raw = h.raw().await;
    let swap = swap_request(&h.mint, 9).await;
    let (request, event) = raw.request("crash-2", op::SWAP, json!(swap), exp());
    let key = replay::key(&raw.keys.public_key(), &request.id);
    let executing = Record::Executing {
        event_id: event.id.to_hex(),
        digest: replay::digest(&request).unwrap(),
    };
    replay::write(&h.mint, &key, &executing).await.unwrap();

    let reply = raw.call(&event).await;
    let signatures = ok(&reply)["signatures"].as_array().unwrap().len();
    assert_eq!(signatures, swap.outputs().len());
    assert_eq!(raw.call(&event).await, reply);
}

/// The record survives a restart of the process.
#[tokio::test(flavor = "multi_thread")]
async fn replay_survives_restart() {
    let mut h = harness(1, 20).await;
    let mut raw = h.raw().await;
    let swap = swap_request(&h.mint, 34).await;
    let (_, event) = raw.request("restart-1", op::SWAP, json!(swap), exp());
    let first = raw.call(&event).await;
    ok(&first);
    h.restart().await;
    assert_eq!(raw.call(&event).await, first);
}

/// A replay is served before the rate limiter, so it never becomes `rate_limited`. The new
/// requests go out as one burst, so the result doesn't depend on round-trip speed.
#[tokio::test(flavor = "multi_thread")]
async fn rate_limit_refuses_new_requests_but_not_replays() {
    let h = harness(1, 1).await;
    let mut raw = h.raw().await;
    let swap = swap_request(&h.mint, 3).await;
    let (_, event) = raw.request("rl-1", op::SWAP, json!(swap), exp());
    let first = raw.call(&event).await;
    ok(&first);
    let burst: Vec<Event> = (0..6)
        .map(|n| {
            raw.request(&format!("rl-k{n}"), op::KEYSETS, Value::Null, exp())
                .1
        })
        .collect();
    for e in &burst {
        raw.send(e).await;
    }
    let replies = raw.collect(&burst, WAIT).await;
    assert_eq!(replies.len(), burst.len());
    // The swap just spent the bucket's only token; the burst lands well inside one second.
    let mut admitted = 0;
    for reply in replies.values() {
        match &reply.outcome {
            Outcome::Ok(_) => admitted += 1,
            Outcome::Err(_) => assert_eq!(named(reply), code::RATE_LIMITED),
        }
    }
    assert!(
        admitted <= 1,
        "a 1/s limit admitted {admitted} of a burst of 6"
    );
    assert_eq!(
        raw.call(&event).await,
        first,
        "replay must not be rate limited"
    );
}

/// Minting and melting are refused, and info doesn't advertise them.
#[tokio::test(flavor = "multi_thread")]
async fn mint_and_melt_refused_on_local_issue() {
    let h = harness(1, 20).await;
    let mut raw = h.raw().await;
    for operation in [op::MINT_QUOTE, op::MINT, op::MELT_QUOTE, op::MELT] {
        let (_, event) = raw.request(&format!("u-{operation}"), operation, json!({}), exp());
        assert_eq!(
            named(&raw.call(&event).await),
            code::UNSUPPORTED,
            "{operation}"
        );
    }
    let (_, info) = raw.request("info-1", op::INFO, Value::Null, exp());
    let info = raw.call(&info).await;
    for nut in ["4", "5"] {
        let methods = &ok(&info)["nuts"][nut]["methods"];
        assert!(
            methods.as_array().is_none_or(|m| m.is_empty()),
            "NUT-{nut} advertises {methods}"
        );
        assert_eq!(
            ok(&info)["nuts"][nut]["disabled"],
            json!(true),
            "NUT-{nut} must say disabled"
        );
    }
}

/// Malformed and wrong-version requests get `bad_request`; forged, wrong-key and untagged
/// events get no reply at all.
#[tokio::test(flavor = "multi_thread")]
async fn malformed_forged_and_wrong_key_requests() {
    let h = harness(1, 20).await;
    let mut raw = h.raw().await;

    let malformed = raw.event(r#"{"v":1,"id":"bad-1"}"#);
    assert_eq!(named(&raw.call(&malformed).await), code::BAD_REQUEST);
    let (_, bad_body) = raw.request("bad-2", op::SWAP, json!({"inputs": 7}), exp());
    assert_eq!(named(&raw.call(&bad_body).await), code::BAD_REQUEST);
    let wrong_v = raw.event(
        &json!({"v": 9, "id": "bad-3", "op": op::KEYSETS, "body": null, "exp": exp()}).to_string(),
    );
    assert_eq!(named(&raw.call(&wrong_v).await), code::BAD_REQUEST);

    let plain =
        json!({"v": 1, "id": "silent", "op": op::KEYSETS, "body": null, "exp": exp()}).to_string();
    let stranger = Keys::generate().public_key();
    let wrong_key = raw.sealed(&plain, &stranger, &h.keys.public_key());
    let untagged = raw.sealed(&plain, &h.keys.public_key(), &stranger);
    let mut forged = raw.event(&plain);
    forged.content = raw.event(&plain).content; // valid ciphertext, signature no longer matches
    for event in [&wrong_key, &untagged, &forged] {
        raw.send(event).await;
        assert!(
            raw.replies(event, 1, Duration::from_secs(2))
                .await
                .is_empty(),
            "unanswerable event was answered"
        );
    }
    // The listener is still healthy.
    let (_, info) = raw.request("after", op::KEYSETS, Value::Null, exp());
    ok(&raw.call(&info).await);
}

#[test]
fn init_refuses_over_an_existing_mint() {
    let dir = tempfile::tempdir().unwrap();
    let home = MintHome::at(dir.path());
    home.init().unwrap();
    let loaded = home.load().unwrap();
    assert!(home.init().is_err(), "second init must refuse");
    assert_eq!(
        home.load().unwrap().keys.public_key(),
        loaded.keys.public_key(),
        "the refused init must not touch the existing mint"
    );
    // Also refuses over a stray file or symlink named `mint`.
    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("mint"), b"").unwrap();
    assert!(MintHome::at(other.path()).init().is_err());
    let _: &Path = home.dir();
}

async fn total_issued(mint: &Mint) -> u64 {
    mint.total_issued()
        .await
        .unwrap()
        .values()
        .map(|a| a.to_u64())
        .sum()
}

async fn receive_file(h: &Harness, file: &Path) -> Amount {
    let token = std::fs::read_to_string(file).unwrap();
    h.wallet()
        .await
        .receive(token.trim(), ReceiveOptions::default())
        .await
        .unwrap()
}

/// `issue` writes a 0600 token a real wallet receives over the relay, and cdk records it.
#[tokio::test(flavor = "multi_thread")]
async fn issue_writes_a_token_a_wallet_receives() {
    use std::os::unix::fs::PermissionsExt;
    let h = harness(1, 20).await;
    let dir = tempfile::tempdir().unwrap();
    assert!(issue::issue(&h.mint, dir.path(), &h.url, 0).await.is_err());
    let done = issue::issue(&h.mint, dir.path(), &h.url, 100)
        .await
        .unwrap();
    assert_eq!(done.amount, 100);
    let mode = std::fs::metadata(&done.file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(total_issued(&h.mint).await, 100);
    assert_eq!(receive_file(&h, &done.file).await, Amount::from(100));
    assert!(
        issue::reconcile(&h.mint, dir.path(), &h.url)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Interrupted before anything was signed: the next run signs the SAME journaled outputs once.
#[tokio::test(flavor = "multi_thread")]
async fn issue_interrupted_before_signing_is_finished_once() {
    let h = harness(1, 20).await;
    let dir = tempfile::tempdir().unwrap();
    let id = issue::begin(&h.mint, 77).await.unwrap();
    assert_eq!(total_issued(&h.mint).await, 0);
    let done = issue::reconcile(&h.mint, dir.path(), &h.url).await.unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].id, id);
    assert!(
        issue::reconcile(&h.mint, dir.path(), &h.url)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(total_issued(&h.mint).await, 77, "re-issued");
    assert_eq!(receive_file(&h, &done[0].file).await, Amount::from(77));
}

/// Interrupted after signing, before the token file: the file is rebuilt from the journal and
/// nothing is signed again.
#[tokio::test(flavor = "multi_thread")]
async fn issue_interrupted_after_signing_rewrites_the_file() {
    let h = harness(1, 20).await;
    let dir = tempfile::tempdir().unwrap();
    let id = issue::begin(&h.mint, 40).await.unwrap();
    issue::sign(&h.mint, &id).await.unwrap();
    assert!(matches!(
        issue::read(&h.mint, &id).await.unwrap(),
        Some(issue::Entry::Committed { .. })
    ));
    let done = issue::reconcile(&h.mint, dir.path(), &h.url).await.unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!(total_issued(&h.mint).await, 40);
    assert_eq!(receive_file(&h, &done[0].file).await, Amount::from(40));
    assert!(matches!(
        issue::read(&h.mint, &id).await.unwrap(),
        Some(issue::Entry::Written { amount: 40, .. })
    ));
}

fn stage_executing_record(request: &Request, event: &Event) -> Record {
    Record::Executing {
        event_id: event.id.to_hex(),
        digest: replay::digest(request).unwrap(),
    }
}

async fn stage_executing(h: &Harness, raw: &Raw, request: &Request, event: &Event) -> String {
    let key = replay::key(&raw.keys.public_key(), &request.id);
    replay::write(&h.mint, &key, &stage_executing_record(request, event))
        .await
        .unwrap();
    key
}

/// Leave the database exactly as cdk's swap leaves it when the process dies between its setup
/// transaction and finalize: inputs Pending, outputs recorded unsigned, saga `SetupComplete`.
async fn stage_setup_complete(mint: &Mint, swap: &SwapRequest) {
    use cdk_common::mint::{Operation, OperationKind, Saga, SwapSagaState};
    let amount: u64 = swap.inputs().iter().map(|p| p.amount.to_u64()).sum();
    let id = uuid::Uuid::now_v7();
    let operation = Operation::new(
        id,
        OperationKind::Swap,
        Amount::from(amount),
        Amount::from(amount),
        Amount::ZERO,
        None,
        None,
    );
    let mut tx = mint.localstore().begin_transaction().await.unwrap();
    let mut proofs = tx
        .add_proofs(swap.inputs().clone(), None, &operation)
        .await
        .unwrap();
    tx.update_proofs_state(&mut proofs, State::Pending)
        .await
        .unwrap();
    tx.add_blinded_messages(None, swap.outputs(), &operation)
        .await
        .unwrap();
    tx.add_saga(&Saga::new_swap(id, SwapSagaState::SetupComplete))
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

fn nut(response: &Response) -> u16 {
    match &response.outcome {
        Outcome::Err(ErrorBody {
            code: ErrorCode::Nut(code),
            ..
        }) => *code,
        other => panic!("expected a NUT error, got {other:?}"),
    }
}

/// Killed inside cdk's swap (setup committed, finalize not): before a restart the re-send gets
/// the ambiguous 11002 and stays `executing`; after the restart cdk compensates the saga and the
/// re-send executes, once.
#[tokio::test(flavor = "multi_thread")]
async fn killed_mid_swap_is_compensated_on_restart_then_executes() {
    let mut h = harness(1, 20).await;
    let mut raw = h.raw().await;
    let swap = swap_request(&h.mint, 11).await;
    let (request, event) = raw.request("setup-1", op::SWAP, json!(swap), exp());
    let key = stage_executing(&h, &raw, &request, &event).await;
    stage_setup_complete(&h.mint, &swap).await;

    assert_eq!(nut(&raw.call(&event).await), 11002);
    assert!(matches!(
        replay::read(&h.mint, &key).await.unwrap(),
        Some(Record::Executing { .. })
    ));

    h.restart().await;
    let reply = raw.call(&event).await;
    let signatures = ok(&reply)["signatures"].as_array().unwrap().len();
    assert_eq!(signatures, swap.outputs().len());
    assert_eq!(raw.call(&event).await, reply);
}

/// Some outputs of an `executing` swap signed and some not: never answered as success, never
/// recorded.
#[tokio::test(flavor = "multi_thread")]
async fn partially_signed_executing_swap_is_internal() {
    let h = harness(1, 20).await;
    let mut raw = h.raw().await;
    let swap = swap_request(&h.mint, 3).await; // outputs 1 + 2
    assert!(swap.outputs().len() >= 2);
    let first = swap.outputs()[0].clone();
    let inputs = fund(&h.mint, first.amount.to_u64()).await;
    h.mint
        .process_swap_request(SwapRequest::new(inputs, vec![first]))
        .await
        .unwrap();
    let (request, event) = raw.request("partial-1", op::SWAP, json!(swap), exp());
    let key = stage_executing(&h, &raw, &request, &event).await;
    for _ in 0..2 {
        let reply = raw.call(&event).await;
        assert_eq!(named(&reply), code::INTERNAL);
        assert_eq!(detail(&reply), "swap partially signed");
    }
    assert!(matches!(
        replay::read(&h.mint, &key).await.unwrap(),
        Some(Record::Executing { .. })
    ));
}

/// `executing`, nothing signed, re-sent after `exp`: `expired` is recorded and the swap never
/// runs, however often it is re-sent.
#[tokio::test(flavor = "multi_thread")]
async fn executing_unsigned_after_exp_records_expired() {
    let h = harness(1, 20).await;
    let mut raw = h.raw().await;
    let swap = swap_request(&h.mint, 6).await;
    let (request, event) = raw.request("exp-exec", op::SWAP, json!(swap), unix_time() + 2);
    let key = stage_executing(&h, &raw, &request, &event).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(named(&raw.call(&event).await), code::EXPIRED);
    assert_eq!(named(&raw.call(&event).await), code::EXPIRED);
    assert!(matches!(
        replay::read(&h.mint, &key).await.unwrap(),
        Some(Record::Completed { .. })
    ));
    // Not executed: the same swap under a fresh id still succeeds.
    let (_, fresh) = raw.request("exp-exec-2", op::SWAP, json!(swap), exp());
    ok(&raw.call(&fresh).await);
}

/// A definitive refusal is recorded and replayed, and it moved nothing.
#[tokio::test(flavor = "multi_thread")]
async fn definitive_refusal_is_recorded_and_moves_nothing() {
    let h = harness(1, 20).await;
    let mut raw = h.raw().await;
    let inputs = fund(&h.mint, 10).await;
    let keyset = active_keyset(&h.mint);
    let unbalanced = SwapRequest::new(inputs.clone(), premint(keyset, 8).blinded_messages());
    let (request, event) = raw.request("unbal-1", op::SWAP, json!(unbalanced), exp());
    let first = raw.call(&event).await;
    assert_eq!(nut(&first), 11005);
    assert_eq!(raw.call(&event).await, first);
    let key = replay::key(&raw.keys.public_key(), &request.id);
    assert!(matches!(
        replay::read(&h.mint, &key).await.unwrap(),
        Some(Record::Completed { .. })
    ));
    let balanced = SwapRequest::new(inputs, premint(keyset, 10).blinded_messages());
    let (_, good) = raw.request("unbal-2", op::SWAP, json!(balanced), exp());
    ok(&raw.call(&good).await);
}

/// The production `issue` path: a mint that is built, not started. The issued signature rows
/// survive the next `run`'s saga recovery, and NUT-09 restore returns exactly the journaled
/// signatures.
#[tokio::test(flavor = "multi_thread")]
async fn issue_on_unstarted_mint_survives_recovery_and_restores() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("mint.sqlite");
    let keys = Keys::generate();
    let url = mint_url(&keys).unwrap();
    let seed = seed();
    backend::open(&db, &seed, &url)
        .await
        .unwrap()
        .stop()
        .await
        .unwrap();

    let built = backend::build(&db, &seed, &url).await.unwrap();
    let id = issue::begin(&built, 25).await.unwrap();
    issue::sign(&built, &id).await.unwrap();
    let Some(issue::Entry::Committed {
        outputs,
        signatures,
        ..
    }) = issue::read(&built, &id).await.unwrap()
    else {
        panic!("not committed");
    };
    drop(built);

    let mint = backend::open(&db, &seed, &url).await.unwrap();
    assert_eq!(total_issued(&mint).await, 25);
    let blinded: Vec<_> = outputs.iter().map(|o| o.blinded.clone()).collect();
    match replay::signed_outputs(&mint, &blinded).await.unwrap() {
        replay::Signed::All(restored) => assert_eq!(json!(restored), json!(signatures)),
        _ => panic!("issued outputs do not restore"),
    }
    let done = issue::reconcile(&mint, dir.path(), &url).await.unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!(total_issued(&mint).await, 25);
    mint.stop().await.unwrap();
}

/// Petar, 2026-11-11: the operator names the mint and wallets read it from NUT-06 info. cdk keeps
/// the info it first stored and ignores the builder on later starts, so a rename must still reach
/// the info a wallet fetches, including a legacy mint whose stored info says "Maxplayer credits".
#[tokio::test(flavor = "multi_thread")]
async fn mint_name_is_served_and_a_rename_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("mint.sqlite");
    let keys = Keys::generate();
    let url = mint_url(&keys).unwrap();
    let seed = seed();
    let name_of = |info: cdk::nuts::MintInfo| info.name.unwrap_or_default();

    let mint = backend::open(&db, &seed, &url).await.unwrap();
    assert_eq!(name_of(mint.mint_info().await.unwrap()), backend::MINT_NAME);
    mint.stop().await.unwrap();

    let mint = backend::open_named(&db, &seed, &url, "io-seller")
        .await
        .unwrap();
    assert_eq!(name_of(mint.mint_info().await.unwrap()), "io-seller");
    // What a wallet receives for `info`.
    let served = match maxplayer_mint::dispatch::execute(&mint, op::INFO, json!({})).await {
        Outcome::Ok(value) => value,
        Outcome::Err(error) => panic!("info refused: {error:?}"),
    };
    assert_eq!(served["name"], "io-seller");
    mint.stop().await.unwrap();

    let mint = backend::open_named(&db, &seed, &url, "io-seller 2")
        .await
        .unwrap();
    assert_eq!(name_of(mint.mint_info().await.unwrap()), "io-seller 2");
    mint.stop().await.unwrap();
}

#[test]
fn mint_name_is_kept_in_mint_toml_and_validated() {
    let dir = tempfile::tempdir().unwrap();
    let home = MintHome::at(dir.path());
    home.init_named(Some("io-seller".into())).unwrap();
    let secrets = home.load().unwrap();
    assert_eq!(secrets.config.effective_name(&secrets.keys), "io-seller");
    home.set_name("renamed").unwrap();
    let config = home.load().unwrap().config;
    assert_eq!(config.name.as_deref(), Some("renamed"));
    assert_eq!(config.rate_limit, 20, "other settings kept");
    for bad in ["", " padded", "x mint=https://a.test", "quote\"d"] {
        assert!(home.set_name(bad).is_err(), "{bad:?}");
    }
    let secrets = home.load().unwrap();
    assert_eq!(secrets.config.effective_name(&secrets.keys), "renamed");

    let unnamed = tempfile::tempdir().unwrap();
    let home = MintHome::at(unnamed.path());
    home.init().unwrap();
    // Unnamed: `maxplayer-mint-<8 hex>`, like an unnamed seller's `maxplayer-seller-<8 hex>`, and
    // shown by wallets (the old shared default was not).
    let secrets = home.load().unwrap();
    let default = secrets.config.effective_name(&secrets.keys);
    assert_eq!(
        default,
        format!(
            "maxplayer-mint-{}",
            &secrets.keys.public_key().to_hex()[..8]
        )
    );
    assert_eq!(
        maxplayer_core::mint_wire::display_mint_name(Some(&default)),
        Some(default.as_str())
    );
    assert!(
        !std::fs::read_to_string(unnamed.path().join("mint/mint.toml"))
            .unwrap()
            .contains("name"),
        "an unnamed mint.toml stays as before"
    );
}

#[test]
fn second_run_on_the_same_mint_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let home = MintHome::at(dir.path());
    home.init().unwrap();
    let held = home.lock_run().unwrap();
    assert!(home.lock_run().is_err(), "a second listener got the lock");
    // No lock file to delete: the lock is on the mint directory itself.
    let entries: Vec<_> = std::fs::read_dir(home.dir())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    for name in &entries {
        assert_ne!(name.to_string_lossy(), "run.lock");
    }
    drop(held);
    home.lock_run().expect("lock released on drop");
}

/// The real binary: while one `run` serves, a second `run` on the same home exits with an error
/// instead of serving (it would hang here serving if `run` skipped the lock).
#[tokio::test(flavor = "multi_thread")]
async fn second_run_process_exits_while_first_serves() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    let relay = LocalRelay::new(RelayBuilder::default());
    relay.run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let dir = tempfile::tempdir().unwrap();
    let home = MintHome::at(dir.path());
    home.init().unwrap();
    std::fs::write(
        home.dir().join("mint.toml"),
        format!("relays = [{relay_url:?}]\nrate_limit = 20\n"),
    )
    .unwrap();
    let root = dir.path().to_owned();
    tokio::task::spawn_blocking(move || {
        let bin = env!("CARGO_BIN_EXE_maxplayer-mint");
        // The deprecated `run` alias still serves and still takes the single-listener lock, so the
        // `serve` below is refused by it exactly as by another `serve`.
        let mut first = Command::new(bin)
            .arg("run")
            .env("MAXPLAYER_HOME", &root)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let stderr = first.stderr.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(line) if line.contains("serving") => break,
                Ok(_) => continue,
                Err(_) => {
                    let _ = first.kill();
                    panic!("first run never started serving");
                }
            }
        }
        let mut second = Command::new(bin)
            .arg("serve")
            .env("MAXPLAYER_HOME", &root)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = second.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() >= deadline {
                let _ = second.kill();
                let _ = second.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let _ = first.kill();
        let _ = first.wait();
        let status = status.expect("second run kept running next to the first");
        let mut err = String::new();
        std::io::Read::read_to_string(&mut second.stderr.take().unwrap(), &mut err).unwrap();
        assert!(!status.success());
        assert!(err.contains("already serving"), "stderr: {err}");
    })
    .await
    .unwrap();
}

/// Pre-upgrade safety probe: the old planner selects a credit target. A valid
/// inline cosignature ensures this reaches quote planning, not an earlier gate.
#[tokio::test(flavor = "multi_thread")]
async fn credits_first_preupgrade_bind_replans_without_spend_or_journal() {
    use maxplayer_core::{
        authorize_pay::{AuthorizePayRequest, JobClass, authorize_pay_async},
        budget::BudgetGate,
        home,
        receipt::{ReceiptPreimage, ReceiptProtocol, result_content_hash_hex},
    };
    use nostr_sdk::secp256k1::Message;
    let h = harness(1, 100).await;
    // Pin the old target failure with the actual sidecar and CDK quote call.
    let target_wallet = h.wallet().await;
    let quote_error = target_wallet
        .mint_quote(
            cdk::nuts::PaymentMethod::BOLT11,
            Some(Amount::from(100)),
            None,
            None,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(quote_error.contains("unsupported"), "{quote_error}");
    assert_eq!(target_wallet.total_balance().await.unwrap(), Amount::ZERO);
    let dir = tempfile::tempdir().unwrap();
    let mut home = home::bootstrap(dir.path()).unwrap();
    home.config.allow_real_mints = true;
    home.config.relay_url = h.relay_urls[0].clone();
    // An unopened local source: any source HTTP access would fail, proving the
    // reported target-quote refusal precedes even a source melt quote.
    let source = "https://127.0.0.1:1";
    home.config.accepted_mints = vec![source.into()];
    let keys = Keys::parse(&home::read_secret_key_hex(&home).unwrap()).unwrap();
    let answer = "credits-first safety probe";
    let hash = result_content_hash_hex(answer);
    let preimage = ReceiptPreimage {
        protocol: ReceiptProtocol::V1,
        job_hash: "bb".repeat(32),
        offer_id: "aa".repeat(32),
        amount: 100,
        unit: "sat".into(),
        buyer_pubkey: keys.public_key().to_hex(),
        seller_pubkey: keys.public_key().to_hex(),
        delivery_integrity_hash: hash.clone(),
        delivery_kind: "inline".into(),
        exec_metadata_commitment: "none".into(),
        creq_hash: None,
    };
    let request = AuthorizePayRequest {
        payment_id: None,
        private_evidence: None,
        job_id: preimage.offer_id.clone(),
        result_id: "cc".repeat(32),
        job_class: JobClass::FromScratch,
        delivery_integrity_hash: hash.clone(),
        job_hash: preimage.job_hash.clone(),
        seller_pubkey: preimage.seller_pubkey.clone(),
        amount_sats: 100,
        repo: String::new(),
        branch: String::new(),
        commit_oid: hash,
        inline_answer: Some(answer.into()),
        seller_signature: keys
            .sign_schnorr(&Message::from_digest(preimage.digest_bytes()))
            .to_string(),
        creq_hash: None,
        accepted_mints: vec![h.url.clone(), "https://127.0.0.1:2".into()],
        realized_mint: Some(source.into()),
        contribution: None,
        payment_mode: maxplayer_core::gateway::PaymentMode::Sat,
    };
    let mut gate = BudgetGate::from_home(&home).unwrap();
    let error = authorize_pay_async(&home, &mut gate, request)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("target mint quote"), "{error}");
    if std::env::var_os("MAXPLAYER_TEST_PREUPGRADE").is_some() {
        // Run with the target skip reverted to prove the upgrade assumption.
        assert!(error.contains("unsupported"), "{error}");
    } else {
        assert!(
            error.contains("127.0.0.1:2"),
            "must reach the HTTPS target: {error}"
        );
        assert!(
            !error.contains("unsupported"),
            "must not quote the credit target: {error}"
        );
    }
    assert_eq!(gate.spent(), 0);
    for path in ["payment-journal", "crossmint-journal", "spent.jsonl"] {
        assert!(!home.root.join(path).exists(), "unexpected {path}");
    }
    eprintln!("UPGRADE SAFETY: {error}; spent=0, no payment/hop journals or budget ledger");
}

#[tokio::test(flavor = "multi_thread")]
async fn credits_first_real_sidecar_direct_seller_locked_payment() {
    use cdk::nuts::SpendingConditions;
    use maxplayer_core::{
        crossmint::plan_payment, payment::PaymentTerms, payment_wallet::CdkSellerReceive,
    };
    let h = harness(1, 100).await;
    let buyer = h.wallet().await;
    let token = Token::new(
        h.url.parse().unwrap(),
        fund(&h.mint, 100).await,
        None,
        CurrencyUnit::Sat,
    );
    buyer
        .receive(&token.to_string(), ReceiveOptions::default())
        .await
        .unwrap();
    let seller = Keys::generate();
    let seller_key: cdk::nuts::SecretKey = seller.secret_key().to_secret_hex().parse().unwrap();
    // Lightning-first seller ordering must not obstruct direct credits.
    let listed = vec!["https://lightning.example".into(), h.url.clone()];
    let plan = plan_payment(&h.url, &listed, true).unwrap();
    assert!(!plan.is_hop());
    let terms = PaymentTerms::new(
        plan.realized_mint().clone(),
        Amount::from(10),
        CurrencyUnit::Sat,
        seller.public_key(),
        seller_key.public_key(),
    );
    let sent = buyer
        .prepare_send(
            Amount::from(10),
            SendOptions {
                conditions: Some(SpendingConditions::new_p2pk(seller_key.public_key(), None)),
                ..SendOptions::default()
            },
        )
        .await
        .unwrap()
        .confirm(None)
        .await
        .unwrap();
    let seller_wallet = h.wallet().await;
    let receive = CdkSellerReceive::new(&seller_wallet, seller_key);
    let accepted = listed.iter().map(|m| m.parse().unwrap()).collect();
    assert_eq!(
        receive
            .receive(&sent, &terms, &accepted, plan.realized_mint())
            .await
            .unwrap(),
        Amount::from(10)
    );
    assert_eq!(buyer.total_balance().await.unwrap(), Amount::from(90));
    assert_eq!(
        seller_wallet.total_balance().await.unwrap(),
        Amount::from(10)
    );
    assert!(
        receive
            .receive(&sent, &terms, &accepted, plan.realized_mint())
            .await
            .is_err(),
        "never redeem twice"
    );
}

#[path = "support/https_mint.rs"]
mod https_mint;

/// Child process confines SSL_CERT_FILE to this fixture; no process-global TLS
/// configuration races with other tests. The actual sidecar and both HTTPS mints
/// stay alive in the parent's Tokio runtime.
#[tokio::test(flavor = "multi_thread")]
async fn credits_first_real_sidecar_and_https_hop() {
    use cdk::wallet::types::ProofInfo;
    use maxplayer_core::{buyer_fund, home};
    let credits = harness(1, 100).await;
    let source = https_mint::start().await;
    let target = https_mint::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut home = home::bootstrap(dir.path()).unwrap();
    home::save_config(&mut home, |c| {
        c.accepted_mints = vec![source.url.clone()];
        c.extra_mints = vec![credits.url.clone()];
        c.relay_url = credits.relay_urls[0].clone();
        c.allow_real_mints = true;
        c.per_job_budget_sats = 1_000;
    })
    .unwrap();
    // Authentic CDK proofs. Insert the issued funding into the buyer DB, without
    // requiring a parent-process TLS override just to receive test funding.
    let wallet = buyer_fund::open_wallet_at_mint_async(&home, &source.url)
        .await
        .unwrap();
    let mut rows = Vec::new();
    for (mint, url, amount) in [
        (&source.mint, &source.url, 256),
        (&credits.mint, &credits.url, 5),
    ] {
        for proof in fund(mint, amount).await {
            rows.push(
                ProofInfo::new(
                    proof,
                    url.parse().unwrap(),
                    State::Unspent,
                    CurrencyUnit::Sat,
                )
                .unwrap(),
            );
        }
    }
    wallet.localstore.update_proofs(rows, vec![]).await.unwrap();
    let ca = dir.path().join("fixture-ca.pem");
    std::fs::write(&ca, format!("{}{}", source.certificate, target.certificate)).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--ignored",
            "--exact",
            "credits_first_https_hop_child",
            "--nocapture",
        ])
        .env("CREDITS_FIRST_TEST_HOME", dir.path())
        .env("CREDITS_FIRST_TEST_TARGET", &target.url)
        .env("SSL_CERT_FILE", &ca)
        .env("NO_PROXY", "127.0.0.1,localhost");
    let output = tokio::task::spawn_blocking(move || child.output().unwrap())
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "invoked only by the HTTPS fixture parent with isolated TLS roots"]
async fn credits_first_https_hop_child() {
    use maxplayer_core::{
        authorize_pay::{AuthorizePayRequest, JobClass, authorize_pay_async},
        budget::BudgetGate,
        home,
        receipt::{ReceiptPreimage, ReceiptProtocol, result_content_hash_hex},
        wallet_ops,
    };
    use nostr_sdk::secp256k1::Message;
    let root = std::env::var("CREDITS_FIRST_TEST_HOME").expect("fixture parent required");
    let target = std::env::var("CREDITS_FIRST_TEST_TARGET").unwrap();
    let home = home::bootstrap(root).unwrap();
    let source = home.config.default_mint().to_owned();
    let credit = home.config.extra_mints[0].clone();
    let keys = Keys::parse(&home::read_secret_key_hex(&home).unwrap()).unwrap();
    let answer = "credits-first actual HTTPS hop";
    let hash = result_content_hash_hex(answer);
    let preimage = ReceiptPreimage {
        protocol: ReceiptProtocol::V1,
        job_hash: "bb".repeat(32),
        offer_id: "aa".repeat(32),
        amount: 100,
        unit: "sat".into(),
        buyer_pubkey: keys.public_key().to_hex(),
        seller_pubkey: keys.public_key().to_hex(),
        delivery_integrity_hash: hash.clone(),
        delivery_kind: "inline".into(),
        exec_metadata_commitment: "none".into(),
        creq_hash: None,
    };
    let request = AuthorizePayRequest {
        payment_id: None,
        private_evidence: None,
        job_id: preimage.offer_id.clone(),
        result_id: "cc".repeat(32),
        job_class: JobClass::FromScratch,
        delivery_integrity_hash: hash.clone(),
        job_hash: preimage.job_hash.clone(),
        seller_pubkey: preimage.seller_pubkey.clone(),
        amount_sats: 100,
        repo: String::new(),
        branch: String::new(),
        commit_oid: hash,
        inline_answer: Some(answer.into()),
        seller_signature: keys
            .sign_schnorr(&Message::from_digest(preimage.digest_bytes()))
            .to_string(),
        creq_hash: None,
        accepted_mints: vec![credit.clone(), target.clone()],
        realized_mint: Some(source.clone()),
        contribution: None,
        payment_mode: maxplayer_core::gateway::PaymentMode::Sat,
    };
    let mut gate = BudgetGate::from_home(&home).unwrap();
    // Receipt delivery is outside this mint fixture: the plain local relay does
    // not provide the auth-on-connect receipt handshake. Assert the hop itself
    // settled through production authorize_pay, and that retry cannot melt twice.
    let first = authorize_pay_async(&home, &mut gate, request.clone()).await;
    let directory = maxplayer_core::crossmint_hop::hop_journal_dir(&home);
    let entries: Vec<_> = std::fs::read_dir(&directory)
        .unwrap_or_else(|e| panic!("no hop journal: {e}; pay={first:?}"))
        .collect();
    assert_eq!(entries.len(), 1);
    let records = std::fs::read_to_string(entries[0].as_ref().unwrap().path()).unwrap();
    let records: Vec<Value> = records
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        records.iter().any(|r| r["record"] == "planned"
            && r["source_mint"] == source
            && r["target_mint"] == target),
        "{records:?}; {first:?}"
    );
    assert!(
        records
            .iter()
            .any(|r| r["record"] == "settled" && r["minted_sats"] == 100),
        "{records:?}; {first:?}"
    );
    let balances = wallet_ops::balances_async(&home).await.unwrap();
    let held = |rows: &[wallet_ops::MintBalance], mint: &str| {
        rows.iter()
            .find(|r| r.mint_url == mint)
            .unwrap()
            .balance_sats
    };
    assert_eq!(
        held(&balances, &credit),
        5,
        "insufficient credits stay untouched"
    );
    assert!(held(&balances, &source) <= 156, "source paid the full hop");
    let spent = gate.spent();
    let _ = authorize_pay_async(&home, &mut gate, request).await;
    let retry = wallet_ops::balances_async(&home).await.unwrap();
    assert_eq!(
        held(&retry, &source),
        held(&balances, &source),
        "no second melt"
    );
    assert_eq!(held(&retry, &credit), 5);
    assert_eq!(gate.spent(), spent, "no second budget charge");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_info_overlay_survives_restart_preserving_metadata_and_keyset() {
    let mut h = harness(1, 1000).await;
    let keyset = active_keyset(&h.mint);
    let mut stored = h.mint.mint_info().await.unwrap();
    stored.name = Some("operator configured name".into());
    stored.version = None;
    h.mint.set_mint_info(stored).await.unwrap();
    for restart in [false, true] {
        if restart {
            h.restart().await;
        }
        let mut raw = h.raw().await;
        let (_, event) = raw.request(
            if restart {
                "after-restart"
            } else {
                "before-restart"
            },
            op::INFO,
            Value::Null,
            exp(),
        );
        let response = raw.call(&event).await;
        let info = ok(&response);
        assert_eq!(info["name"], "operator configured name");
        assert_eq!(
            info["version"],
            format!("maxplayer-mint/{}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(info["maxplayer_mint"]["build"], env!("MINT_SIDECAR_BUILD"));
        assert_eq!(info["maxplayer_mint"]["durable_replay"], true);
        assert_eq!(active_keyset(&h.mint), keyset);
        let _: cdk::nuts::MintInfo = serde_json::from_value(info.clone()).unwrap();
    }
}
