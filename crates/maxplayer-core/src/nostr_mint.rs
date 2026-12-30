//! Wallet-side transport for a Cashu mint reached over Nostr relays (`nostr://<npub>`).
//!
//! [`NostrMintConnector`] implements cdk's [`MintConnector`]: every call becomes one kind-23410
//! request ([`crate::mint_wire`]) and waits for a kind-23411 reply signed by the npub in the mint
//! URL. Everything above the connector (pay path, receipts, budget) is unchanged; an `https://` mint
//! keeps cdk's own `HttpClient` exactly as before. A `nostr://` mint never makes an HTTP request.
//!
//! Lost replies are handled here, below core: with no valid reply the connector re-sends the
//! IDENTICAL signed event (same event id, same request id) every `resend_every` until `window`
//! runs out, then returns [`Error::Timeout`] — ambiguous, never definitive, so cdk keeps pending
//! proofs instead of compensating them away. The mint rebuilds the original reply for a replayed
//! swap (spec §3.3), so a re-send after a lost reply completes normally.
//!
//! A request goes out as soon as ONE relay is connected; a relay that is slow or unreachable gets
//! the same request when it connects or on the next re-send, and never delays it. By default each
//! request uses its own short-lived relay connection, so the connector holds no state tied to one
//! tokio runtime (the payment worker runs its own runtime). A long-running process opts in to one
//! shared connection per signer and relay list ([`NostrMintConnector::with_persistent_connections`]):
//! it is kept per tokio runtime, dropped with that runtime, and logs each relay that becomes
//! unreachable or reachable again (it keeps retrying; nothing is skipped). Product wallets sign requests and
//! sign in to the relay with the home's registered key ([`NostrMintConnector::with_identity`]):
//! relay.maxplayer.ai only accepts writes from registered keys (email signup spec v2.12 §2.1,
//! option C, Bob 2026-10-22). The mint therefore sees which npub made each request. Without an
//! identity (tests, diagnostics) every request uses a fresh throwaway key, as before.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cdk::cdk_database::{self, WalletDatabase};
use cdk::error::{ErrorCode as NutErrorCode, ErrorResponse};
use cdk::mint_url::MintUrl;
use cdk::nuts::{
    BatchCheckMintQuoteRequest, BatchMintRequest, CheckStateRequest, CheckStateResponse,
    CurrencyUnit, Id, KeySet, KeysResponse, KeysetResponse, MeltRequest, MintInfo, MintRequest,
    MintResponse, PaymentMethod, RestoreRequest, RestoreResponse, SwapRequest, SwapResponse,
};
use cdk::wallet::{
    AuthWallet, LnurlPayInvoiceResponse, LnurlPayResponse, MintConnector, Wallet, WalletBuilder,
};
use cdk::{
    Error, MeltQuoteCreateResponse, MeltQuoteRequest, MeltQuoteResponse, MintQuoteRequest,
    MintQuoteResponse,
};
use nostr_sdk::nips::nip44::{self, Version};
use nostr_sdk::prelude::{
    Client, ClientMessage, Event, EventBuilder, EventId, Filter, Keys, Kind, PublicKey, Relay,
    RelayMessage, RelayNotification, RelayPoolNotification, RelayUrl, SubscriptionId, Tag,
    Timestamp,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::mint_wire::{
    self, ErrorBody, ErrorCode, FALLBACK_RELAYS, MAX_PLAINTEXT_BYTES, Outcome, PROTOCOL_VERSION,
    REQUEST_KIND, RESPONSE_KIND, Request, Response, code, op,
};

/// Total time one request may wait for a reply, re-sends included (spec §3.3).
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(30);
/// Interval between identical re-sends while no valid reply has arrived.
pub const DEFAULT_RESEND_EVERY: Duration = Duration::from_secs(5);
/// How long to wait for at least one relay connection before failing the request.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Extra room an OUTER bound (the pay path's per-leg timeout) must leave past [`DEFAULT_WINDOW`], so
/// the connector always returns its own ambiguous `Error::Timeout` instead of being dropped while
/// its signed request is still valid. Covers the bounded relay disconnect after the window.
pub const OUTER_MARGIN: Duration = Duration::from_secs(10);
/// How long after a wallet saga's last update a `nostr://` request it may have published can still
/// be executed by the mint. Recovery must not unspend or forget that saga's inputs before then.
///
/// Bound: the send saga is stamped at the end of `prepare_send`; the publishing `confirm` is then
/// capped at `DEFAULT_WINDOW + OUTER_MARGIN`, and any request it starts carries an `exp` at most
/// `DEFAULT_WINDOW` later (~70s total). The swap saga `confirm` writes is stamped just before its
/// publish. Five minutes covers that plus [`crate::mint_wire::MAX_CLOCK_SKEW_SECS`] (asserted in a test); a forward wallet clock
/// step larger than the remainder during the window is not covered.
pub const REQUEST_SETTLE: Duration = Duration::from_secs(300);
/// Bound on the relay disconnect after a request, so it cannot stretch past [`OUTER_MARGIN`].
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// The relays a wallet uses for a `nostr://` mint: the home's own `relay_url`, then
/// [`FALLBACK_RELAYS`], without duplicates.
pub fn relays_for(relay_url: &str) -> Vec<String> {
    let mut out = vec![relay_url.to_owned()];
    for relay in FALLBACK_RELAYS {
        if !out
            .iter()
            .any(|known| known.trim_end_matches('/') == relay.trim_end_matches('/'))
        {
            out.push((*relay).to_owned());
        }
    }
    out
}

/// The connector for `mint_url`: [`NostrMintConnector`] for `nostr://`, [`crate::mint_http`] for
/// anything else. A `nostr://` URL that doesn't carry a valid npub is an error, never
/// an HTTP client.
pub fn mint_connector_for(
    mint_url: &MintUrl,
    relay_url: &str,
    identity: Option<Keys>,
) -> Result<Arc<dyn MintConnector + Send + Sync>, Error> {
    if mint_wire::is_nostr_scheme(&mint_url.to_string()) {
        let connector = NostrMintConnector::new(mint_url, relays_for(relay_url))?;
        Ok(Arc::new(match identity {
            Some(keys) => connector.with_identity(keys),
            None => connector,
        }))
    } else {
        Ok(Arc::new(crate::mint_http::client(mint_url.clone())?))
    }
}

/// Build a wallet at `mint_url`. `https://` is [`https_wallet`]. `nostr://` gets a
/// [`NostrMintConnector`] and poll-mode subscriptions (cdk's WebSocket path joins `/v1/ws` onto the
/// mint URL and panics on `nostr://`). `identity` is the home's registered key: a `nostr://`
/// request is signed with it and the relay sign-in uses it, so a membership-gated relay accepts it.
pub fn build_wallet(
    mint_url: &str,
    unit: CurrencyUnit,
    localstore: Arc<dyn WalletDatabase<cdk_database::Error> + Send + Sync>,
    seed: [u8; 64],
    target_proof_count: Option<usize>,
    relay_url: &str,
    identity: Keys,
) -> Result<Wallet, Error> {
    if !mint_wire::is_nostr_scheme(mint_url) {
        return https_wallet(mint_url, unit, localstore, seed, target_proof_count);
    }
    let url = MintUrl::from_str(mint_url)?;
    let connector = NostrMintConnector::new(&url, relays_for(relay_url))?.with_identity(identity);
    nostr_wallet(url, unit, localstore, seed, target_proof_count, connector)
}

/// `Wallet::new` over [`crate::mint_http`] and without cdk's client-side rate limiter, which cdk 0.18 turns on by default (a burst
/// of 20 requests, then 20 a minute, per mint host). Two reasons it stays off here:
/// - it would pace a busy buyer, seller or trade desk to 20 mint requests a minute;
/// - it saves its budget into the wallet database from a detached task. cdk-sqlite waits for a
///   locked database inside the poll, so on a current-thread runtime that write can block the very
///   task that holds the lock (another open of the same wallet, between BEGIN and COMMIT) until the
///   10 s busy timeout expires.
pub fn https_wallet(
    mint_url: &str,
    unit: CurrencyUnit,
    localstore: Arc<dyn WalletDatabase<cdk_database::Error> + Send + Sync>,
    seed: [u8; 64],
    target_proof_count: Option<usize>,
) -> Result<Wallet, Error> {
    let mint_url = MintUrl::from_str(mint_url)?;
    WalletBuilder::new()
        .client(crate::mint_http::client(mint_url.clone())?)
        .mint_url(mint_url)
        .unit(unit)
        .localstore(localstore)
        .seed(seed)
        .target_proof_count(target_proof_count.unwrap_or(3))
        .without_rate_limiting()
        .build()
}

/// [`build_wallet`] for a `nostr://` mint with an explicit relay list (tests use a local relay).
pub fn build_wallet_with_relays(
    mint_url: &str,
    unit: CurrencyUnit,
    localstore: Arc<dyn WalletDatabase<cdk_database::Error> + Send + Sync>,
    seed: [u8; 64],
    target_proof_count: Option<usize>,
    relays: Vec<String>,
) -> Result<Wallet, Error> {
    let url = MintUrl::from_str(mint_url)?;
    let connector = NostrMintConnector::new(&url, relays)?;
    nostr_wallet(url, unit, localstore, seed, target_proof_count, connector)
}

/// [`build_wallet`] for a `nostr://` mint with a connector the caller built (its own relays,
/// identity and timing): `maxplayer-trade` reaching its configured mint relays.
pub fn build_wallet_with_connector(
    mint_url: &str,
    unit: CurrencyUnit,
    localstore: Arc<dyn WalletDatabase<cdk_database::Error> + Send + Sync>,
    seed: [u8; 64],
    target_proof_count: Option<usize>,
    connector: NostrMintConnector,
) -> Result<Wallet, Error> {
    let url = MintUrl::from_str(mint_url)?;
    nostr_wallet(url, unit, localstore, seed, target_proof_count, connector)
}

fn nostr_wallet(
    url: MintUrl,
    unit: CurrencyUnit,
    localstore: Arc<dyn WalletDatabase<cdk_database::Error> + Send + Sync>,
    seed: [u8; 64],
    target_proof_count: Option<usize>,
    connector: NostrMintConnector,
) -> Result<Wallet, Error> {
    WalletBuilder::new()
        .mint_url(url)
        .unit(unit)
        .localstore(localstore)
        .seed(seed)
        .target_proof_count(target_proof_count.unwrap_or(3))
        .client(connector)
        .use_http_subscription()
        .without_rate_limiting()
        .build()
}

/// Payload-free evidence for one request. Acceptance never establishes execution outcome.
#[derive(Clone, serde::Serialize)]
pub struct RequestObservation {
    pub mint: String,
    pub op: String,
    pub checked_at: u64,
    pub elapsed_ms: u64,
    pub budget_ms: u64,
    pub attempts: u32,
    /// Request frames queued to relays: scheduled sends plus the re-send after each sign-in.
    /// Queued is not delivered: a reconnecting relay flushes its queue on the next socket.
    pub wire_sends: Option<u32>,
    pub request_event: Option<String>,
    pub reply_ms: Option<u64>,
    /// First authenticated reply to this request that was malformed or used another envelope
    /// version. Ignored (the call kept waiting), so it is evidence, not an answer.
    pub ignored_reply_ms: Option<u64>,
    pub reply_relay: Option<String>,
    pub outcome: String,
    pub reachability: &'static str,
    pub nut_code: Option<u16>,
    /// Exact authenticated body for trusted callers; never serialize or display arbitrary detail.
    #[serde(skip)]
    pub mint_error: Option<ErrorBody>,
    pub envelope_version: Option<u64>,
    pub evidence_lost: bool,
    pub relays: std::collections::BTreeMap<String, RelayEvidence>,
}
#[derive(Debug, Clone, serde::Serialize)]
pub struct RelayEvidence {
    pub connected: bool,
    pub ever_connected: bool,
    pub publish_failed: bool,
    pub acceptance: &'static str,
    pub refused: bool,
    /// The relay sent a NIP-42 challenge on this request's connection.
    pub challenged: bool,
    /// `unknown`, `authenticated`, `failed`, or `timeout` (challenged, not signed in in time).
    pub auth: &'static str,
    pub connection_generation: u32,
    pub auth_generation: Option<u32>,
    /// Connection generation on which the relay refused this request or closed its reply
    /// subscription with an `auth-required:`/`restricted:` reason.
    pub auth_refused_generation: Option<u32>,
    pub refusal_category: Option<&'static str>,
    pub closed_category: Option<&'static str>,
    pub eose: bool,
    pub closed: bool,
    pub notice: bool,
    /// Sign-ins this request observed on the relay (any socket); a new one re-sends its REQ.
    #[serde(skip)]
    pub sign_ins_seen: u32,
    /// Times this request's lifecycle receiver for the relay lagged: a socket or sign-in may have
    /// gone unseen, so its REQ is re-sent.
    #[serde(skip)]
    pub lifecycle_lags: u32,
}
impl Default for RelayEvidence {
    fn default() -> Self {
        Self {
            connected: false,
            ever_connected: false,
            publish_failed: false,
            acceptance: "unknown",
            refused: false,
            challenged: false,
            auth: "unknown",
            connection_generation: 0,
            auth_generation: None,
            auth_refused_generation: None,
            refusal_category: None,
            closed_category: None,
            eose: false,
            closed: false,
            notice: false,
            sign_ins_seen: 0,
            lifecycle_lags: 0,
        }
    }
}
impl std::fmt::Debug for RequestObservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // ErrorBody details are retained for trusted callers, never for diagnostics/logs.
        write!(
            f,
            "{}",
            serde_json::to_string(self).map_err(|_| std::fmt::Error)?
        )
    }
}
impl RequestObservation {
    pub fn message(&self) -> String {
        let evidence = if self.outcome == "local_refusal" {
            "Request refused locally before publication; reduce request size".into()
        } else if self.reply_ms.is_some() {
            match self.outcome.as_str() {
                "ok" => "Mint answered successfully".to_owned(),
                "unsupported_protocol" => format!(
                    "Mint answered using envelope v{}; this tool supports v1. Use compatible tool/mint builds",
                    self.envelope_version.unwrap_or(0)
                ),
                "nut_error" => format!(
                    "Mint answered with NUT {}. Operator: inspect sidecar logs",
                    self.nut_code.unwrap_or(0)
                ),
                other => format!(
                    "Mint answered: {other}. Check mint/tool compatibility, clock and operator logs"
                ),
            }
        } else if self.ignored_reply_ms.is_some() {
            match self.outcome.as_str() {
                "unsupported_protocol" => format!(
                    "Mint replied using envelope v{}; this tool supports v1, so the reply was ignored and no usable answer arrived. Use compatible tool/mint builds",
                    self.envelope_version.unwrap_or(0)
                ),
                _ => "Mint sent a malformed reply; it was ignored and no usable answer arrived. Check mint/tool compatibility and operator logs".into(),
            }
        } else if self.relays.values().any(accepted_open) {
            "Relay accepted the request, but mint did not answer. Offline, incompatible, unsubscribed mint or lost reply cannot be distinguished. Ask the operator to check the sidecar and selected relay; run doctor before a new take".into()
        } else if self.relays.values().any(auth_failed) {
            "Relay sign-in (NIP-42) failed or timed out. Check relay authorization; response visibility on this path is uncertain".into()
        } else if self.relays.values().any(|r| r.closed) {
            "Relay closed this mint-reply subscription. Check relay authorization and sidecar/client connection; cannot observe a response on this path".into()
        } else if self.relays.values().any(|r| r.refused) {
            "Relay refused the request; mint response not observed. Check relay access/auth policy"
                .into()
        } else if !self.relays.values().any(|r| r.connected)
            && self.relays.values().any(|r| r.ever_connected)
        {
            "Relay disconnected while awaiting reply; acceptance unknown. Check network and selected mint relays".into()
        } else if !self.relays.values().any(|r| r.connected) {
            "No configured mint relay reachable. Check network and selected mint-relay URLs".into()
        } else {
            "No relay acknowledgement; request acceptance unknown. Check relay health; do not assume the mint never received it".into()
        };
        let paths = self
            .relays
            .iter()
            .map(|(url, r)| format!("{url}={}", r.acceptance))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "mint {} {} after {:.1}s: {evidence}. Relays: [{paths}]. Execution outcome is independent; retain submitted operations and use status/recover",
            self.mint,
            self.op,
            self.elapsed_ms as f64 / 1000.0
        )
    }
}

/// A relay that challenged and then rejected or never completed NIP-42 sign-in.
fn auth_failed(r: &RelayEvidence) -> bool {
    r.auth == "failed" || r.auth == "timeout"
}

/// On its current socket the relay rejected sign-in AND refused this request (or closed its reply
/// subscription) for lack of it, and never accepted the request: positive evidence that this path
/// cannot carry a reply. A stale failure from an earlier socket, a dropped socket, or a relay
/// that challenges without requiring sign-in does not qualify.
fn refused_for_sign_in(r: &RelayEvidence) -> bool {
    let current = Some(r.connection_generation);
    r.connected
        && r.auth == "failed"
        && r.auth_generation == current
        && r.auth_refused_generation == current
        && r.acceptance != "accepted"
}

/// A relay that accepted the request and kept its reply subscription open: the path on which an
/// answer could have been observed.
fn accepted_open(r: &RelayEvidence) -> bool {
    r.acceptance == "accepted" && !r.closed
}

// Untrusted relay text is reduced to an allowlisted NIP-01 prefix, never echoed.
fn reason_category(reason: &str) -> &'static str {
    match reason.split(':').next().unwrap_or_default() {
        "auth-required" | "restricted" => "auth",
        "rate-limited" => "rate_limit",
        "blocked" | "pow" => "policy",
        "invalid" => "invalid",
        _ => "unknown",
    }
}
fn collect_lifecycle(
    receivers: &mut [(String, tokio::sync::broadcast::Receiver<RelayNotification>)],
    observation: &mut RequestObservation,
) {
    let mut lost = false;
    for (url, receiver) in receivers {
        for _ in 0..1024 {
            let evidence = observation.relays.entry(url.clone()).or_default();
            match receiver.try_recv() {
                Ok(RelayNotification::Authenticated) => {
                    evidence.auth = "authenticated";
                    evidence.auth_generation = Some(evidence.connection_generation);
                    evidence.sign_ins_seen = evidence.sign_ins_seen.saturating_add(1);
                }
                Ok(RelayNotification::AuthenticationFailed) => {
                    evidence.auth = "failed";
                    evidence.auth_generation = Some(evidence.connection_generation);
                }
                Ok(RelayNotification::Message {
                    message: RelayMessage::Auth { .. },
                }) => evidence.challenged = true,
                Ok(RelayNotification::RelayStatus { status }) => {
                    let connected = status == nostr_sdk::prelude::RelayStatus::Connected;
                    if connected && !evidence.connected {
                        evidence.connection_generation =
                            evidence.connection_generation.saturating_add(1);
                    }
                    evidence.connected = connected;
                    evidence.ever_connected |= connected;
                    if !connected {
                        evidence.auth_generation = None;
                        evidence.challenged = false;
                        // Sign-in state, success or failure, belongs to the socket that ended.
                        if evidence.auth == "authenticated" || evidence.auth == "failed" {
                            evidence.auth = "unknown";
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                    evidence.lifecycle_lags = evidence.lifecycle_lags.saturating_add(1);
                    lost = true;
                }
                Err(_) => break,
                _ => {}
            }
        }
    }
    if lost {
        observation.evidence_lost = true;
    }
}

/// What a request's reply subscription on a relay was last sent for: the socket (connection
/// generation), the sign-ins and the receiver lags this request has seen there. Taken from the
/// request's own ordered notifications, so a change always shows up as a different value.
fn subscribed_for(observation: &RequestObservation, url: &str) -> (u32, u32, u32) {
    observation.relays.get(url).map_or((0, 0, 0), |r| {
        (r.connection_generation, r.sign_ins_seen, r.lifecycle_lags)
    })
}

/// A cdk mint connector that talks to a `nostr://<npub>` mint over Nostr relays.
#[derive(Debug, Clone)]
pub struct NostrMintConnector {
    mint_url: MintUrl,
    mint_pk: PublicKey,
    relays: Vec<String>,
    window: Duration,
    resend_every: Duration,
    connect_timeout: Duration,
    /// Signs every request and the relay sign-in. `None`: a fresh throwaway key per request.
    /// (`Keys`' `Debug` prints only the public key.)
    identity: Option<Keys>,
    /// Share one long-lived relay connection ([`Self::with_persistent_connections`]).
    persistent: bool,
    last_observation: Arc<std::sync::Mutex<Option<RequestObservation>>>,
}

impl NostrMintConnector {
    /// Connector for a `nostr://<npub>` mint URL using `relays`.
    pub fn new(mint_url: &MintUrl, relays: Vec<String>) -> Result<Self, Error> {
        let raw = mint_url.to_string();
        let npub = mint_wire::nostr_mint_npub(&raw)
            .ok_or_else(|| Error::Custom(format!("not a nostr:// mint url: {raw}")))?;
        let mint_pk = PublicKey::parse(npub)
            .map_err(|error| Error::Custom(format!("invalid mint npub {npub}: {error}")))?;
        if relays.is_empty() {
            return Err(Error::Custom(
                "no relays configured for nostr:// mint".into(),
            ));
        }
        // An unusable URL would otherwise be skipped silently and leave the connector waiting.
        // Stored as the SDK spells them, once each, so evidence keys and the shared-connection
        // key match what the relay pool reports for equivalent spellings.
        let mut normalized: Vec<String> = Vec::with_capacity(relays.len());
        for relay in &relays {
            let parsed = RelayUrl::parse(relay)
                .map_err(|error| Error::Custom(format!("invalid mint relay {relay}: {error}")))?;
            let key = relay_key(&parsed);
            if !normalized.contains(&key) {
                normalized.push(key);
            }
        }
        let relays = normalized;
        Ok(Self {
            mint_url: mint_url.clone(),
            mint_pk,
            relays,
            window: DEFAULT_WINDOW,
            resend_every: DEFAULT_RESEND_EVERY,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            identity: None,
            persistent: false,
            last_observation: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    /// Keep one relay connection open, signed in, for every request with this identity and relay
    /// list on the current tokio runtime (any connector built the same way shares it), instead of
    /// opening and signing in per request. For long-running processes (`maxplayer-trade serve`).
    /// Applies only with [`Self::with_identity`]: a throwaway key signs one request and never
    /// shares a connection. The connection is dropped with its runtime; when none of its relays
    /// is connected and none is still connecting, the next request opens a fresh one instead of
    /// waiting for the SDK's reconnect backoff.
    pub fn with_persistent_connections(mut self) -> Self {
        self.persistent = true;
        self
    }

    /// Sign every request, and sign in to the relays, with `keys` (the home's registered key)
    /// instead of a throwaway key. A membership-gated relay refuses a throwaway key's sign-in, and
    /// the mint's reply is encrypted to `keys`.
    pub fn with_identity(mut self, keys: Keys) -> Self {
        self.identity = Some(keys);
        self
    }

    /// Override the reply window, re-send interval and connect timeout (tests keep them short).
    pub fn with_timing(
        mut self,
        window: Duration,
        resend_every: Duration,
        connect: Duration,
    ) -> Self {
        self.window = window;
        self.resend_every = resend_every;
        self.connect_timeout = connect;
        self
    }

    /// Bounded diagnostic side-channel for CDK users; this is never a financial result.
    pub fn last_observation(&self) -> Option<RequestObservation> {
        self.last_observation.lock().ok().and_then(|v| v.clone())
    }

    /// The mint's Nostr public key (the npub in its URL).
    pub fn mint_pubkey(&self) -> PublicKey {
        self.mint_pk
    }

    /// Send one request and return the mint's `ok` JSON, or the mapped error.
    ///
    /// The whole call, relay connect included, ends at `deadline = start + window`. The request's
    /// `exp` is [`request_exp`] of the same start: the mint refuses from that second on, which is
    /// never later than the deadline, so once the window has passed a compliant mint with a
    /// synchronized clock can no longer execute it (spec §3.1). The call can return BEFORE the
    /// deadline with an ambiguous error (every reachable relay refused sign-in, the relay pool
    /// closed, or the mint answered `rate_limited` to one copy) while a queued or relayed copy of the request is still executable until `exp`; a
    /// mint clock behind by up to `MAX_CLOCK_SKEW_SECS` extends that. Recovery's
    /// `REQUEST_SETTLE` hold, measured from the saga's last update rather than from this return,
    /// is what covers both. Nothing past the deadline is awaited except a bounded disconnect.
    pub async fn call_raw(&self, operation: &str, body: Value) -> Result<Value, Error> {
        self.call_observed(operation, body).await.0
    }

    /// The same request and financial mapping, with independently retained diagnostic evidence.
    pub async fn call_observed(
        &self,
        operation: &str,
        body: Value,
    ) -> (Result<Value, Error>, RequestObservation) {
        let start = Instant::now();
        let mut observation = RequestObservation {
            mint: self.mint_url.to_string(),
            op: operation.into(),
            checked_at: unix_now_ms() / 1000,
            elapsed_ms: 0,
            budget_ms: self.window.as_millis() as u64,
            attempts: 0,
            wire_sends: None,
            request_event: None,
            reply_ms: None,
            ignored_reply_ms: None,
            reply_relay: None,
            outcome: "unanswered".into(),
            reachability: "unanswered",
            nut_code: None,
            mint_error: None,
            envelope_version: None,
            evidence_lost: false,
            relays: self
                .relays
                .iter()
                .map(|r| (r.trim_end_matches('/').to_owned(), RelayEvidence::default()))
                .collect(),
        };
        // Keep the relay state machine off callers' stacks: admission and recovery compose
        // several request futures, including in deeply nested debug-build test futures.
        let result = Box::pin(self.call_evidenced(operation, body, &mut observation, start)).await;
        observation.elapsed_ms = start.elapsed().as_millis() as u64;
        observation.reachability = if observation.outcome == "local_refusal" {
            "not_checked"
        } else if observation.reply_ms.is_some() {
            "answered"
        } else if observation.ignored_reply_ms.is_some() {
            // Evidence of a reply, not an answer: the call waited out its window.
            "unusable_reply"
        } else if observation.relays.values().any(accepted_open) {
            // The best path decides: one relay that accepted with its reply subscription open
            // outranks auth failures, closed subscriptions or refusals on other relays.
            "unanswered"
        } else if observation.relays.values().any(auth_failed) {
            "auth_failed"
        } else if observation.relays.values().any(|r| r.closed) {
            "subscription_closed"
        } else if observation.relays.values().any(|r| r.refused) {
            "relay_refused"
        } else if !observation.relays.values().any(|r| r.ever_connected) {
            "relay_unreachable"
        } else {
            "acceptance_unknown"
        };
        if let Ok(mut last) = self.last_observation.lock() {
            *last = Some(observation.clone());
        }
        (result, observation)
    }

    async fn call_evidenced(
        &self,
        operation: &str,
        body: Value,
        observation: &mut RequestObservation,
        start: Instant,
    ) -> Result<Value, Error> {
        use nostr_sdk::prelude::RelayStatus;
        let started_unix_ms = unix_now_ms();
        let deadline = Instant::now() + self.window;
        let request = Request {
            v: PROTOCOL_VERSION,
            id: random_id()?,
            op: operation.to_owned(),
            body,
            exp: request_exp(started_unix_ms, self.window),
        };
        let plaintext = serde_json::to_string(&request)
            .map_err(|error| Error::Custom(format!("encode {operation} request: {error}")))?;
        if plaintext.len() > MAX_PLAINTEXT_BYTES {
            observation.outcome = "local_refusal".into();
            // Nothing was published, so a definitive refusal is honest.
            return Err(Error::HttpError(
                Some(413),
                format!(
                    "{operation} request is {} bytes, over the {MAX_PLAINTEXT_BYTES}-byte NIP-44 limit",
                    plaintext.len()
                ),
            ));
        }

        let keys = self.identity.clone().unwrap_or_else(Keys::generate);
        let content = nip44::encrypt(keys.secret_key(), &self.mint_pk, &plaintext, Version::V2)
            .map_err(|error| Error::Custom(format!("encrypt {operation} request: {error}")))?;
        let event = EventBuilder::new(Kind::Custom(REQUEST_KIND), content)
            .tag(Tag::public_key(self.mint_pk))
            .sign_with_keys(&keys)
            .map_err(|error| Error::Custom(format!("sign {operation} request: {error}")))?;

        observation.request_event = Some(event.id.to_hex());
        let pooled = match &self.identity {
            Some(identity) if self.persistent => Some(self.pooled(identity).await),
            _ => None,
        };
        let client = match &pooled {
            Some(pooled) => pooled.client.clone(),
            None => {
                let client = crate::relay_transport::client(keys.clone());
                client.automatic_authentication(true);
                for relay in &self.relays {
                    let _ = client.add_relay(relay.as_str()).await;
                }
                client
            }
        };
        // Subscribe to lifecycle notifications before connection/auth starts. Receivers are
        // drained without spawning tasks, so cancellation cannot leak collectors.
        let mut lifecycle = Vec::new();
        for (url, relay) in client.relays().await {
            lifecycle.push((relay_key(&url), relay.notifications()));
        }
        // A shared connection is already up, maybe signed in, and no notification will say so
        // again: seed this request's evidence from its current state. What the receivers above
        // caught before that read is older than it, so it is discarded instead of counted twice.
        // Only evidence is seeded: every relay still gets this request's subscription on its
        // current socket, and again after any sign-in this request sees (below).
        if let Some(pooled) = &pooled {
            use tokio::sync::broadcast::error::TryRecvError;
            for (_, receiver) in &mut lifecycle {
                while !matches!(
                    receiver.try_recv(),
                    Err(TryRecvError::Empty | TryRecvError::Closed)
                ) {}
            }
            for (url, relay) in client.relays().await {
                if !relay.is_connected() {
                    continue;
                }
                let url = relay_key(&url);
                let auth = pooled.auth(&url);
                let evidence = observation.relays.entry(url).or_default();
                evidence.connected = true;
                evidence.ever_connected = true;
                evidence.connection_generation = 1;
                match auth {
                    LinkAuth::Unknown => {}
                    LinkAuth::Challenged => evidence.challenged = true,
                    LinkAuth::Authenticated | LinkAuth::Failed => {
                        evidence.challenged = true;
                        evidence.auth = if auth == LinkAuth::Authenticated {
                            "authenticated"
                        } else {
                            "failed"
                        };
                        evidence.auth_generation = Some(1);
                    }
                }
            }
        }
        let mut notifications = client.notifications();
        if pooled.is_none() {
            client.connect().await;
        }
        // Send as soon as ONE relay is connected. `Client::wait_for_connection` waits for EVERY
        // relay (or the timeout), so one unreachable relay cost the full connect timeout on every
        // request (field report 2026-11-16: 5.3 s per request, a maker lock missed its deadline).
        // A relay that connects later gets this request as soon as it does (below).
        let relays: Vec<(String, Relay)> = client
            .relays()
            .await
            .into_iter()
            .map(|(url, relay)| (relay_key(&url), relay))
            .collect();
        wait_for_first_connection(&relays, self.connect_timeout.min(remaining(deadline))).await;
        collect_lifecycle(&mut lifecycle, observation);
        if !relays.iter().any(|(_, relay)| relay.is_connected()) {
            if pooled.is_none() {
                disconnect(&client).await;
            }
            // Same class as an unreachable HTTPS mint today (connection refused): ambiguous.
            return Err(Error::HttpError(
                None,
                format!(
                    "no relay reachable for mint {} ({:?})",
                    self.mint_url, self.relays
                ),
            ));
        }

        // This request's reply subscription. Only replies to this request event match it.
        let subscription = SubscriptionId::generate();
        let filter = Filter::new()
            .kind(Kind::Custom(RESPONSE_KIND))
            .pubkey(keys.public_key())
            .author(self.mint_pk)
            .event(event.id)
            .since(Timestamp::now() - Duration::from_secs(10));
        // The subscription goes out raw on each relay once it is connected, never registered with
        // the SDK, and is closed when this call ends or is cancelled ([`CallGuard`]). It is sent
        // again on every new socket and after every sign-in this call sees: a relay that requires
        // sign-in (relay.maxplayer.ai) refuses an EVENT sent before sign-in (`auth-required:`) and
        // never delivers live events to a REQ it saw before sign-in. Each REQ is followed by this
        // request's EVENT (once the first send is due) on the same socket, so the reply cannot
        // beat the subscription. Nothing is queued for a relay that is not connected: the SDK
        // would send it whenever that relay connects, maybe after `exp` and after this call
        // returned. Relays that never ask for sign-in see exactly REQ-then-EVENT, no wait.
        let mut guard = CallGuard {
            pooled: pooled.clone(),
            relays: relays.clone(),
            subscription: subscription.clone(),
            req_sent: HashMap::new(),
        };
        let send_event =
            |relay: &Relay| relay.send_msg(ClientMessage::event(event.clone())).is_ok();
        let count_send = |observation: &mut RequestObservation, url: &str, queued: bool| {
            if queued {
                observation.wire_sends = Some(observation.wire_sends.unwrap_or(0) + 1);
            } else {
                observation
                    .relays
                    .entry(url.to_owned())
                    .or_default()
                    .publish_failed = true;
            }
        };
        let accept_reply = |reply: &Event,
                            relay_url: &RelayUrl,
                            observation: &mut RequestObservation|
         -> Option<Result<Value, Error>> {
            let elapsed_ms = start.elapsed().as_millis() as u64;
            let result = self.accept(
                reply,
                &event.id,
                &keys,
                &request.id,
                observation,
                elapsed_ms,
            )?;
            observation.reply_ms = Some(start.elapsed().as_millis() as u64);
            observation.reply_relay = Some(relay_url.to_string());
            Some(result)
        };
        // One pool notification: a usable reply ends the call; relay messages are evidence.
        let handle = |notification: RelayPoolNotification,
                      observation: &mut RequestObservation|
         -> Option<Result<Value, Error>> {
            match notification {
                RelayPoolNotification::Event {
                    event: reply,
                    relay_url,
                    ..
                } => accept_reply(&reply, &relay_url, observation),
                // The pool reports an event id as `Event` once, from the first relay; the same
                // reply from another relay comes only as a raw message. Read both, so a receiver
                // that lagged over the first copy still gets the answer.
                RelayPoolNotification::Message {
                    relay_url,
                    message: RelayMessage::Event { event: reply, .. },
                } => accept_reply(&reply, &relay_url, observation),
                RelayPoolNotification::Message { relay_url, message } => {
                    let r = observation
                        .relays
                        .entry(relay_url.to_string().trim_end_matches('/').to_owned())
                        .or_default();
                    match message {
                        // Refusal text is untrusted and never reflected, only its prefix.
                        RelayMessage::Ok {
                            event_id,
                            status,
                            message,
                        } if event_id == event.id => {
                            if status {
                                // A later acceptance supersedes the pre-sign-in refusal.
                                r.acceptance = "accepted";
                                r.refused = false;
                                r.publish_failed = false;
                                r.refusal_category = None;
                            } else {
                                let category = reason_category(&message);
                                r.refused = true;
                                r.publish_failed = true;
                                r.refusal_category = Some(category);
                                if category == "auth" {
                                    r.auth_refused_generation = Some(r.connection_generation);
                                }
                                if r.acceptance != "accepted" {
                                    r.acceptance = "refused";
                                }
                            }
                        }
                        RelayMessage::Closed {
                            subscription_id,
                            message,
                        } if subscription_id.as_ref() == &subscription => {
                            let category = reason_category(&message);
                            r.closed = true;
                            r.closed_category = Some(category);
                            if category == "auth" {
                                r.auth_refused_generation = Some(r.connection_generation);
                            }
                        }
                        RelayMessage::EndOfStoredEvents(id) if id.as_ref() == &subscription => {
                            r.eose = true
                        }
                        RelayMessage::Notice(_) => r.notice = true,
                        _ => {}
                    }
                    None
                }
                _ => None,
            }
        };

        let mut next_send = Instant::now();
        let outcome = 'call: loop {
            collect_lifecycle(&mut lifecycle, observation);
            // Bring relay-message evidence (OK, CLOSED) up to date with the lifecycle evidence
            // just drained, so the checks below never see a sign-in failure without the
            // acceptance that arrived alongside it.
            // Bounded like `collect_lifecycle`, so a flooding relay can't starve the deadline check.
            for _ in 0..1024 {
                match notifications.try_recv() {
                    Ok(notification) => {
                        if let Some(result) = handle(notification, observation) {
                            break 'call result;
                        }
                    }
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                        observation.evidence_lost = true
                    }
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                    Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                        break 'call Err(Error::HttpError(None, "relay pool closed".into()));
                    }
                }
            }
            // Every relay we reached refused this request for lack of sign-in AND rejected
            // sign-in, both on its current socket: no path can carry a reply, so say so now
            // instead of waiting out the window. A failed sign-in alone proves nothing (many
            // relays challenge without requiring it), so it never triggers this.
            let reachable: Vec<&RelayEvidence> = observation
                .relays
                .values()
                .filter(|r| r.ever_connected)
                .collect();
            // Lost relay messages (a lagged receiver) may have held the acceptance: no fast-fail.
            if !observation.evidence_lost
                && !reachable.is_empty()
                && reachable.iter().all(|r| refused_for_sign_in(r))
            {
                break Err(Error::HttpError(
                    None,
                    crate::relay_refusal::with_hint(format!(
                        "relay sign-in (NIP-42) failed on every reachable relay for mint {}",
                        self.mint_url
                    )),
                ));
            }
            // Nothing new goes out once the window has passed: the request may already be
            // past its `exp`, and nobody would wait for the reply.
            if Instant::now() >= deadline {
                break Err(Error::Timeout);
            }
            // Every relay was shut down (a shared connection retired by another request): none
            // can reconnect or carry a reply, so don't wait out the window. Ambiguous.
            if relays
                .iter()
                .all(|(_, r)| matches!(r.status(), RelayStatus::Terminated | RelayStatus::Banned))
            {
                break Err(Error::HttpError(
                    None,
                    format!("all relays closed for mint {}", self.mint_url),
                ));
            }
            // (Re)send the subscription on each connected relay whose socket, or sign-in, is new
            // since it was last sent; then the request, once sending has started.
            for (url, relay) in &relays {
                if !relay.is_connected() {
                    continue;
                }
                let sent_for = subscribed_for(observation, url);
                if guard.req_sent.get(url) == Some(&sent_for) {
                    continue;
                }
                guard.req_sent.insert(url.clone(), sent_for);
                let _ = relay.send_msg(ClientMessage::req(subscription.clone(), filter.clone()));
                // The re-sent REQ reopens a subscription the relay CLOSEd before sign-in.
                if let Some(r) = observation.relays.get_mut(url) {
                    r.closed = false;
                    r.closed_category = None;
                    r.eose = false;
                }
                if observation.attempts > 0 {
                    let queued = send_event(relay);
                    count_send(observation, url, queued);
                }
            }
            if Instant::now() >= next_send {
                observation.attempts += 1;
                for (url, relay) in &relays {
                    // Only on the socket that already has the subscription; a relay that
                    // connected since gets both from the loop above on the next pass.
                    let subscribed = relay.is_connected()
                        && guard.req_sent.get(url) == Some(&subscribed_for(observation, url));
                    if subscribed {
                        let queued = send_event(relay);
                        count_send(observation, url, queued);
                    }
                }
                next_send = Instant::now() + self.resend_every;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(10)) => {},
                notification = notifications.recv() => match notification {
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => observation.evidence_lost = true,
                    Err(_) => break Err(Error::HttpError(None, "relay pool closed".into())),
                    Ok(notification) => if let Some(result) = handle(notification, observation) {
                        break result;
                    },
                }
            }
        };
        collect_lifecycle(&mut lifecycle, observation);
        // The call ran out its window on a relay that challenged but never signed in: an auth
        // timeout, not mint silence. Not applied when another path answered or failed first.
        if matches!(outcome, Err(Error::Timeout)) {
            for r in observation.relays.values_mut() {
                if r.challenged && r.auth == "unknown" && r.acceptance != "accepted" {
                    r.auth = "timeout";
                }
            }
        }
        // Closes this request's subscription; on a shared connection, also makes sure nothing it
        // queued can go out later.
        drop(guard);
        if pooled.is_none() {
            disconnect(&client).await;
        }
        outcome
    }

    /// The shared connection for `identity` and this connector's relays on the current runtime,
    /// opened on first use by one request while concurrent ones wait for it. Replaced by a fresh
    /// one when none of its relays is connected and none is still connecting (or it has had a
    /// whole connect timeout): the SDK would otherwise wait out its reconnect backoff (10 s and
    /// more) while a new socket connects at once.
    async fn pooled(&self, identity: &Keys) -> Arc<Pooled> {
        let runtime = tokio::runtime::Handle::current();
        let key = PoolKey {
            runtime: runtime.id(),
            signer: identity.public_key().to_hex(),
            relays: self.relays.clone(),
        };
        let (current, opening, created) = {
            let mut pool = lock(&POOL);
            let created = !pool.contains_key(&key);
            let slot = pool.entry(key.clone()).or_default();
            (slot.conn.clone(), slot.opening.clone(), created)
        };
        if created {
            // Forget this runtime's connection when the runtime goes away: its tasks die with it,
            // so a later runtime must never reuse the client. Spawned with POOL unlocked: on a
            // runtime that is shutting down, `spawn` drops the task, running `Evict`, right here.
            let evict = Evict(key.clone());
            drop(runtime.spawn(async move {
                let _evict = evict;
                std::future::pending::<()>().await;
            }));
        }
        if let Some(current) = current
            && current.usable(self.connect_timeout).await
        {
            return current;
        }
        let _opening = opening.lock().await;
        // Another request may have opened one while this one waited.
        let latest = lock(&POOL).get(&key).and_then(|slot| slot.conn.clone());
        if let Some(latest) = latest
            && latest.usable(self.connect_timeout).await
        {
            return latest;
        }
        let fresh = self.open_pooled(identity, runtime).await;
        // Not stored when the runtime is already gone (its slot evicted). The replaced connection
        // is dropped with POOL unlocked.
        let replaced = lock(&POOL)
            .get_mut(&key)
            .and_then(|slot| slot.conn.replace(fresh.clone()));
        drop(replaced);
        fresh
    }

    async fn open_pooled(&self, identity: &Keys, runtime: tokio::runtime::Handle) -> Arc<Pooled> {
        let client = crate::relay_transport::client(identity.clone());
        client.automatic_authentication(true);
        for relay in &self.relays {
            let _ = client.add_relay(relay.as_str()).await;
        }
        let retired = Arc::new(AtomicBool::new(false));
        let mut links = HashMap::new();
        for (url, relay) in client.relays().await {
            let url = relay_key(&url);
            // Both receivers are taken before connecting, so the first status change is seen.
            let link = Arc::new(Mutex::new(RelayLink::new(
                url.clone(),
                relay.clone(),
                retired.clone(),
            )));
            tokio::spawn(watch_link(relay.notifications(), link.clone()));
            links.insert(url, link);
        }
        client.connect().await;
        Arc::new(Pooled {
            client,
            links,
            created: Instant::now(),
            runtime,
            retired,
        })
    }

    /// A valid reply to THIS request, or `None` (ignored: wrong kind, signer, request, version,
    /// bad signature, undecryptable or malformed). An authenticated reply to this request that
    /// is malformed or uses another envelope version is still ignored, exactly as before: the
    /// call keeps waiting for a usable reply and ends `Timeout` at its deadline. It is only
    /// recorded as evidence (`ignored_reply_ms`, `outcome`, `envelope_version`), never as an
    /// answer, so retry and money classification do not change.
    fn accept(
        &self,
        reply: &Event,
        request_event: &EventId,
        keys: &Keys,
        request_id: &str,
        observation: &mut RequestObservation,
        elapsed_ms: u64,
    ) -> Option<Result<Value, Error>> {
        if reply.kind != Kind::Custom(RESPONSE_KIND) || reply.pubkey != self.mint_pk {
            return None;
        }
        if !reply.tags.event_ids().any(|id| id == request_event) {
            return None;
        }
        reply.verify().ok()?;
        let plain = nip44::decrypt(keys.secret_key(), &self.mint_pk, &reply.content).ok()?;
        let mut ignored = |outcome: &str, version: Option<u64>| {
            observation.outcome = outcome.into();
            observation.envelope_version = version;
            observation.ignored_reply_ms.get_or_insert(elapsed_ms);
            None
        };
        let Ok(value) = serde_json::from_str::<Value>(&plain) else {
            // Uncorrelated: the request id is unreadable. Evidence only.
            return ignored("invalid_response", None);
        };
        if value["id"].as_str() != Some(request_id) {
            return None;
        }
        let version = value["v"].as_u64();
        match version {
            None => return ignored("invalid_response", None),
            Some(v) if v != u64::from(PROTOCOL_VERSION) => {
                return ignored("unsupported_protocol", version);
            }
            _ => {}
        }
        let Ok(response) = serde_json::from_value::<Response>(value) else {
            return ignored("invalid_response", version);
        };
        observation.envelope_version = version;
        Some(match response.outcome {
            Outcome::Ok(value) => {
                observation.outcome = "ok".into();
                Ok(value)
            }
            Outcome::Err(error) => {
                observation.mint_error = Some(error.clone());
                match &error.code {
                    ErrorCode::Nut(n) => {
                        observation.outcome = "nut_error".into();
                        observation.nut_code = Some(*n);
                    }
                    ErrorCode::Named(n) => {
                        observation.outcome = match n.as_str() {
                            code::INTERNAL
                            | code::EXPIRED
                            | code::RATE_LIMITED
                            | code::UNSUPPORTED
                            | code::BAD_REQUEST => n.clone(),
                            _ => "unknown_protocol_error".into(),
                        }
                    }
                }
                Err(map_error(error))
            }
        })
    }

    async fn call<T: DeserializeOwned>(&self, operation: &str, body: Value) -> Result<T, Error> {
        let value = self.call_raw(operation, body).await?;
        serde_json::from_value(value)
            .map_err(|error| Error::InvalidMintResponse(format!("{operation}: {error}")))
    }
}

/// Map a wire error to the cdk error the same failure would produce over HTTPS. Definitive only
/// where the mint provably did not execute the request. Arbitrary wire detail stays in the
/// observation's non-serialized ErrorBody, never in a CDK error a caller might display.
pub fn map_error(error: ErrorBody) -> Error {
    match error.code {
        ErrorCode::Nut(nut) => Error::from(ErrorResponse {
            code: NutErrorCode::from_code(nut),
            detail: format!("mint answered NUT {nut}; inspect sidecar logs"),
        }),
        ErrorCode::Named(name) => match name.as_str() {
            code::UNSUPPORTED => Error::HttpError(
                Some(404),
                "mint answered unsupported; upgrade the mint sidecar".into(),
            ),
            // Ambiguous, not 429: the mint's limiter refuses BEFORE it records the request, so
            // another copy of the same signed event (another relay, a scheduled re-send, the
            // re-send after NIP-42 sign-in) can still execute it until `exp`. A definitive 429
            // would let cdk compensate inputs the mint may yet spend (PR #1156 review H1).
            code::RATE_LIMITED => Error::HttpError(
                Some(503),
                "mint answered rate_limited; respect retry backoff".into(),
            ),
            code::BAD_REQUEST | code::EXPIRED => Error::HttpError(
                Some(400),
                format!("mint answered {name}; check clock and request timing"),
            ),
            code::INTERNAL => Error::HttpError(
                Some(500),
                "mint answered internal; inspect sidecar logs".into(),
            ),
            _ => Error::UnknownErrorResponse(
                "mint answered an unknown protocol error; check build compatibility".into(),
            ),
        },
    }
}

/// Time left until `deadline` (zero once it has passed).
fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

async fn disconnect(client: &Client) {
    let _ = tokio::time::timeout(DISCONNECT_TIMEOUT, client.disconnect()).await;
}

/// A relay's URL as an evidence and link key: without a trailing slash, as configured.
fn relay_key(url: &RelayUrl) -> String {
    url.to_string().trim_end_matches('/').to_owned()
}

/// Return once any of `relays` is connected, none can connect any more (all terminated or banned,
/// or none configured), or after `timeout`. Woken by status changes, not by polling.
async fn wait_for_first_connection(relays: &[(String, Relay)], timeout: Duration) {
    use nostr_sdk::prelude::RelayStatus;
    use std::future::Future;
    use std::task::Poll;
    // Receivers first, so a change between the check and the wait still wakes it.
    let mut receivers: Vec<_> = relays.iter().map(|(_, r)| r.notifications()).collect();
    let done = || {
        relays.iter().any(|(_, r)| r.is_connected())
            || relays
                .iter()
                .all(|(_, r)| matches!(r.status(), RelayStatus::Terminated | RelayStatus::Banned))
    };
    let _ = tokio::time::timeout(timeout, async {
        while !done() {
            let mut changes: Vec<_> = receivers.iter_mut().map(|r| Box::pin(r.recv())).collect();
            std::future::poll_fn(|cx| {
                if changes.iter_mut().any(|c| c.as_mut().poll(cx).is_ready()) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
        }
    })
    .await;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What one request leaves on the relays, undone when the request ends or is cancelled (its
/// future dropped): its reply subscription is closed on every socket that has it, so a shared
/// connection does not collect one subscription per cancelled request. A shared relay that is
/// down with messages still queued (maybe this request's) is shut down and its connection
/// retired: the SDK would otherwise send them whenever that relay comes back, after `exp`.
struct CallGuard {
    pooled: Option<Arc<Pooled>>,
    relays: Vec<(String, Relay)>,
    subscription: SubscriptionId,
    /// Per relay: what the subscription was last sent for ([`subscribed_for`]).
    req_sent: HashMap<String, (u32, u32, u32)>,
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        // A short-lived connection is disconnected as a whole right after.
        let Some(pooled) = &self.pooled else {
            return;
        };
        for (url, relay) in &self.relays {
            if !relay.is_connected() {
                if relay.queue() > 0 {
                    relay.disconnect();
                    pooled.retired.store(true, Ordering::SeqCst);
                }
                continue;
            }
            if self.req_sent.contains_key(url) {
                let _ = relay.send_msg(ClientMessage::close(self.subscription.clone()));
            }
        }
    }
}

/// One shared connection: same runtime, signer and relay list (in order).
#[derive(Clone, PartialEq, Eq, Hash)]
struct PoolKey {
    runtime: tokio::runtime::Id,
    signer: String,
    relays: Vec<String>,
}

#[derive(Default)]
struct PoolSlot {
    conn: Option<Arc<Pooled>>,
    /// Held by the one request opening a connection; concurrent requests wait for it instead of
    /// each opening (and logging) their own.
    opening: Arc<tokio::sync::Mutex<()>>,
}

static POOL: LazyLock<Mutex<HashMap<PoolKey, PoolSlot>>> = LazyLock::new(Default::default);

/// A shared relay connection ([`NostrMintConnector::with_persistent_connections`]).
struct Pooled {
    client: Client,
    /// Per relay (URL without trailing slash): link state, see [`RelayLink`].
    links: HashMap<String, Arc<Mutex<RelayLink>>>,
    created: Instant,
    runtime: tokio::runtime::Handle,
    /// Not reused by later requests ([`CallGuard`], [`RelayLink::drain`]).
    retired: Arc<AtomicBool>,
}

impl Pooled {
    /// Sign-in state of the relay's CURRENT socket, read now (not when a background task last
    /// ran): `Unknown` unless known to belong to that socket.
    fn auth(&self, url: &str) -> LinkAuth {
        let Some(link) = self.links.get(url) else {
            return LinkAuth::Unknown;
        };
        let (auth, lines) = {
            let mut link = lock(link);
            let lines = link.drain();
            (link.current(), lines)
        };
        for line in lines {
            eprintln!("{line}");
        }
        auth
    }

    /// Not retired, and some relay is connected or one is still connecting within the first
    /// connect timeout.
    async fn usable(&self, connect_timeout: Duration) -> bool {
        use nostr_sdk::prelude::RelayStatus;
        if self.retired.load(Ordering::SeqCst) {
            return false;
        }
        let statuses: Vec<RelayStatus> = self
            .client
            .relays()
            .await
            .values()
            .map(|r| r.status())
            .collect();
        statuses.contains(&RelayStatus::Connected)
            || (self.created.elapsed() < connect_timeout
                && statuses.iter().any(|s| {
                    matches!(
                        s,
                        RelayStatus::Initialized | RelayStatus::Pending | RelayStatus::Connecting
                    )
                }))
    }
}

impl Drop for Pooled {
    // Requests hold their own reference, so this runs after the last one finishes. On a runtime
    // that is shutting down the task is dropped instead (its sockets go with the runtime).
    fn drop(&mut self) {
        let client = self.client.clone();
        drop(self.runtime.spawn(async move { client.shutdown().await }));
    }
}

/// Removes a runtime's shared connection when the runtime drops its tasks.
struct Evict(PoolKey);

impl Drop for Evict {
    fn drop(&mut self) {
        // Dropped after POOL is unlocked (end of statement).
        let removed = lock(&POOL).remove(&self.0);
        drop(removed);
    }
}

/// Sign-in state of one shared relay's socket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LinkAuth {
    #[default]
    Unknown,
    Challenged,
    Authenticated,
    Failed,
}

/// One shared relay: its sign-in and reachability state, fed from its own notification receiver
/// whenever read ([`Pooled::auth`]) and by [`watch_link`] in the background.
struct RelayLink {
    url: String,
    relay: Relay,
    notifications: tokio::sync::broadcast::Receiver<RelayNotification>,
    /// The shared connection's retirement flag.
    retired: Arc<AtomicBool>,
    auth: LinkAuth,
    /// The socket (`stats().success()`) `auth` was observed on.
    socket: usize,
    state: LinkState,
}

impl RelayLink {
    /// Call before connecting, so the first status change is seen.
    fn new(url: String, relay: Relay, retired: Arc<AtomicBool>) -> Self {
        Self {
            url,
            notifications: relay.notifications(),
            retired,
            relay,
            auth: LinkAuth::Unknown,
            socket: 0,
            state: LinkState::New,
        }
    }

    /// Apply every notification since the last drain; returns the reachability lines to log.
    fn drain(&mut self) -> Vec<String> {
        use tokio::sync::broadcast::error::TryRecvError;
        // Read before draining. A sign-in notification drained now came from this socket or an
        // earlier one; for an earlier one, the later socket's status change follows it in the
        // queue (the SDK counts a socket right after announcing it) and resets the state.
        let socket = self.relay.stats().success();
        let mut lines = Vec::new();
        loop {
            match self.notifications.try_recv() {
                Ok(RelayNotification::RelayStatus { status }) => {
                    // Sign-in belongs to one socket: any status change ends it.
                    self.auth = LinkAuth::Unknown;
                    let (state, line) = link_log(self.state, status, &self.url);
                    self.state = state;
                    lines.extend(line);
                }
                Ok(RelayNotification::Message {
                    message: RelayMessage::Auth { .. },
                }) if self.auth == LinkAuth::Unknown => {
                    (self.auth, self.socket) = (LinkAuth::Challenged, socket)
                }
                Ok(RelayNotification::Authenticated) => {
                    (self.auth, self.socket) = (LinkAuth::Authenticated, socket)
                }
                Ok(RelayNotification::AuthenticationFailed) => {
                    (self.auth, self.socket) = (LinkAuth::Failed, socket)
                }
                Ok(_) => {}
                // Lost notifications may have ended the socket the state belongs to.
                Err(TryRecvError::Lagged(_)) => self.auth = LinkAuth::Unknown,
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
        // A socket that ended with messages still queued (its writer stalled or closing while
        // the relay still read as connected) would send them on the next socket, after the
        // requests that queued them returned and maybe after their `exp`. The SDK announces the
        // drop and then waits at least 7 s before reconnecting; this runs on that announcement
        // (via `watch_link`), so the relay is shut down first and the connection retired.
        if !self.relay.is_connected() && self.relay.queue() > 0 {
            self.relay.disconnect();
            self.retired.store(true, Ordering::SeqCst);
        }
        lines
    }

    fn current(&self) -> LinkAuth {
        if self.relay.is_connected() && self.socket == self.relay.stats().success() {
            self.auth
        } else {
            LinkAuth::Unknown
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LinkState {
    #[default]
    New,
    Up,
    Down,
    Unreachable,
}

/// The next link state after `status`, and the line to log for it: once when a relay first fails
/// to connect or drops, once when it connects again; never per retry. The connection is shared
/// by every mint on these relays, so the line names the relay only.
fn link_log(
    state: LinkState,
    status: nostr_sdk::prelude::RelayStatus,
    relay: &str,
) -> (LinkState, Option<String>) {
    use nostr_sdk::prelude::RelayStatus;
    const MEANWHILE: &str = "retrying in the background; mint requests go out on the other \
                             connected relays meanwhile";
    match (status, state) {
        (RelayStatus::Connected, LinkState::Down | LinkState::Unreachable) => (
            LinkState::Up,
            Some(format!("mint relay {relay} is reachable again")),
        ),
        (RelayStatus::Connected, _) => (LinkState::Up, None),
        (RelayStatus::Disconnected, LinkState::Up) => (
            LinkState::Down,
            Some(format!("mint relay {relay} disconnected; {MEANWHILE}")),
        ),
        (RelayStatus::Disconnected, LinkState::New) => (
            LinkState::Unreachable,
            Some(format!("mint relay {relay} unreachable; {MEANWHILE}")),
        ),
        (_, state) => (state, None),
    }
}

/// Keep one shared relay's link state current and log its reachability changes to stderr.
/// `wake` is a second receiver on the same relay: it only says when to drain.
async fn watch_link(
    mut wake: tokio::sync::broadcast::Receiver<RelayNotification>,
    link: Arc<Mutex<RelayLink>>,
) {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        let ended = matches!(
            wake.recv().await,
            Ok(RelayNotification::Shutdown) | Err(RecvError::Closed)
        );
        let (lines, terminated) = {
            let mut link = lock(&link);
            let lines = link.drain();
            // `Shutdown` can be lost to a lagged receiver; the status set before it cannot.
            let terminated = matches!(
                link.relay.status(),
                nostr_sdk::prelude::RelayStatus::Terminated
                    | nostr_sdk::prelude::RelayStatus::Banned
            );
            (lines, terminated)
        };
        for line in lines {
            eprintln!("{line}");
        }
        if ended || terminated {
            return;
        }
    }
}

/// A fresh request id. An OS RNG failure is an ambiguous error before anything is published, never
/// a panic inside the payment worker.
fn random_id() -> Result<String, Error> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| Error::Custom(format!("request id: {error}")))?;
    Ok(hex::encode(bytes))
}

/// `exp` for a request started at `started_unix_ms` with `window`: the latest whole unix second not
/// after `start + window`. A synchronized mint refuses when `now >= exp`, so every instant it may
/// still execute the request lies before the connector stops waiting; a mint clock behind by up to
/// `MAX_CLOCK_SKEW_SECS` shifts that later, which the `REQUEST_SETTLE` recovery hold covers. The
/// connector may keep waiting up to 1s past `exp`; that direction is safe.
pub fn request_exp(started_unix_ms: u64, window: Duration) -> u64 {
    let window_ms = u64::try_from(window.as_millis()).unwrap_or(u64::MAX);
    started_unix_ms.saturating_add(window_ms) / 1000
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn unsupported_off_mint(what: &str) -> Error {
    Error::Custom(format!(
        "{what} is not available through a nostr:// mint connector"
    ))
}

#[async_trait]
impl MintConnector for NostrMintConnector {
    async fn fetch_lnurl_pay_request(&self, _url: &str) -> Result<LnurlPayResponse, Error> {
        Err(unsupported_off_mint("LNURL pay request"))
    }

    async fn fetch_lnurl_invoice(&self, _url: &str) -> Result<LnurlPayInvoiceResponse, Error> {
        Err(unsupported_off_mint("LNURL invoice"))
    }

    async fn get_mint_keys(&self) -> Result<Vec<KeySet>, Error> {
        Ok(self
            .call::<KeysResponse>(op::KEYS, Value::Null)
            .await?
            .keysets)
    }

    async fn get_mint_keyset(&self, keyset_id: Id) -> Result<KeySet, Error> {
        let response: KeysResponse = self.call(op::KEYSET, json!({ "id": keyset_id })).await?;
        response
            .keysets
            .into_iter()
            .next()
            .ok_or(Error::UnknownKeySet)
    }

    async fn get_mint_keysets(&self) -> Result<KeysetResponse, Error> {
        self.call(op::KEYSETS, Value::Null).await
    }

    async fn post_mint_quote(
        &self,
        request: MintQuoteRequest,
    ) -> Result<MintQuoteResponse<String>, Error> {
        let method = request.method();
        self.call(
            op::MINT_QUOTE,
            json!({ "method": method, "request": request }),
        )
        .await
    }

    async fn post_mint(
        &self,
        method: &PaymentMethod,
        request: MintRequest<String>,
    ) -> Result<MintResponse, Error> {
        self.call(op::MINT, json!({ "method": method, "request": request }))
            .await
    }

    async fn post_batch_check_mint_quote_status(
        &self,
        method: &PaymentMethod,
        request: BatchCheckMintQuoteRequest<String>,
    ) -> Result<Vec<MintQuoteResponse<String>>, Error> {
        self.call(
            op::MINT_QUOTE_CHECK_BATCH,
            json!({ "method": method, "request": request }),
        )
        .await
    }

    async fn post_batch_mint(
        &self,
        method: &PaymentMethod,
        request: BatchMintRequest<String>,
    ) -> Result<MintResponse, Error> {
        self.call(
            op::MINT_BATCH,
            json!({ "method": method, "request": request }),
        )
        .await
    }

    async fn post_melt_quote(
        &self,
        request: MeltQuoteRequest,
    ) -> Result<MeltQuoteCreateResponse<String>, Error> {
        let method = request.method();
        self.call(
            op::MELT_QUOTE,
            json!({ "method": method, "request": request }),
        )
        .await
    }

    async fn get_mint_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MintQuoteResponse<String>, Error> {
        self.call(
            op::MINT_QUOTE_STATUS,
            json!({ "method": method, "quote": quote_id }),
        )
        .await
    }

    async fn get_melt_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        self.call(
            op::MELT_QUOTE_STATUS,
            json!({ "method": method, "quote": quote_id }),
        )
        .await
    }

    async fn post_melt(
        &self,
        method: &PaymentMethod,
        request: MeltRequest<String>,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        self.call(op::MELT, json!({ "method": method, "request": request }))
            .await
    }

    async fn post_swap(&self, request: SwapRequest) -> Result<SwapResponse, Error> {
        self.call(op::SWAP, to_body(&request)?).await
    }

    async fn get_mint_info(&self) -> Result<MintInfo, Error> {
        self.call(op::INFO, Value::Null).await
    }

    async fn post_check_state(
        &self,
        request: CheckStateRequest,
    ) -> Result<CheckStateResponse, Error> {
        self.call(op::CHECKSTATE, to_body(&request)?).await
    }

    async fn post_restore(&self, request: RestoreRequest) -> Result<RestoreResponse, Error> {
        self.call(op::RESTORE, to_body(&request)?).await
    }

    async fn get_auth_wallet(&self) -> Option<AuthWallet> {
        None
    }

    async fn set_auth_wallet(&self, _wallet: Option<AuthWallet>) {}
}

fn to_body<T: serde::Serialize>(request: &T) -> Result<Value, Error> {
    serde_json::to_value(request).map_err(|error| Error::Custom(format!("encode request: {error}")))
}

/// A shared, type-erased connector (the one a [`Wallet`] already holds), usable where a concrete
/// `MintConnector` type is required.
#[derive(Debug, Clone)]
pub struct SharedMintConnector(pub Arc<dyn MintConnector + Send + Sync>);

#[async_trait]
impl MintConnector for SharedMintConnector {
    async fn fetch_lnurl_pay_request(&self, url: &str) -> Result<LnurlPayResponse, Error> {
        self.0.fetch_lnurl_pay_request(url).await
    }
    async fn fetch_lnurl_invoice(&self, url: &str) -> Result<LnurlPayInvoiceResponse, Error> {
        self.0.fetch_lnurl_invoice(url).await
    }
    async fn get_mint_keys(&self) -> Result<Vec<KeySet>, Error> {
        self.0.get_mint_keys().await
    }
    async fn get_mint_keyset(&self, keyset_id: Id) -> Result<KeySet, Error> {
        self.0.get_mint_keyset(keyset_id).await
    }
    async fn get_mint_keysets(&self) -> Result<KeysetResponse, Error> {
        self.0.get_mint_keysets().await
    }
    async fn post_mint_quote(
        &self,
        request: MintQuoteRequest,
    ) -> Result<MintQuoteResponse<String>, Error> {
        self.0.post_mint_quote(request).await
    }
    async fn post_mint(
        &self,
        method: &PaymentMethod,
        request: MintRequest<String>,
    ) -> Result<MintResponse, Error> {
        self.0.post_mint(method, request).await
    }
    async fn post_batch_check_mint_quote_status(
        &self,
        method: &PaymentMethod,
        request: BatchCheckMintQuoteRequest<String>,
    ) -> Result<Vec<MintQuoteResponse<String>>, Error> {
        self.0
            .post_batch_check_mint_quote_status(method, request)
            .await
    }
    async fn post_batch_mint(
        &self,
        method: &PaymentMethod,
        request: BatchMintRequest<String>,
    ) -> Result<MintResponse, Error> {
        self.0.post_batch_mint(method, request).await
    }
    async fn post_melt_quote(
        &self,
        request: MeltQuoteRequest,
    ) -> Result<MeltQuoteCreateResponse<String>, Error> {
        self.0.post_melt_quote(request).await
    }
    async fn get_mint_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MintQuoteResponse<String>, Error> {
        self.0.get_mint_quote_status(method, quote_id).await
    }
    async fn get_melt_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        self.0.get_melt_quote_status(method, quote_id).await
    }
    async fn post_melt(
        &self,
        method: &PaymentMethod,
        request: MeltRequest<String>,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        self.0.post_melt(method, request).await
    }
    async fn post_swap(&self, request: SwapRequest) -> Result<SwapResponse, Error> {
        self.0.post_swap(request).await
    }
    async fn get_mint_info(&self) -> Result<MintInfo, Error> {
        self.0.get_mint_info().await
    }
    async fn post_check_state(
        &self,
        request: CheckStateRequest,
    ) -> Result<CheckStateResponse, Error> {
        self.0.post_check_state(request).await
    }
    async fn post_restore(&self, request: RestoreRequest) -> Result<RestoreResponse, Error> {
        self.0.post_restore(request).await
    }
    async fn get_auth_wallet(&self) -> Option<AuthWallet> {
        self.0.get_auth_wallet().await
    }
    async fn set_auth_wallet(&self, wallet: Option<AuthWallet>) {
        self.0.set_auth_wallet(wallet).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const G_NPUB: &str = "npub10xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqpkge6d";

    fn named(name: &str) -> Error {
        map_error(ErrorBody {
            code: ErrorCode::Named(name.to_owned()),
            detail: "d".into(),
        })
    }

    fn nut(code: u16) -> Error {
        map_error(ErrorBody {
            code: ErrorCode::Nut(code),
            detail: String::new(),
        })
    }

    /// cdk turns its request limiter on by default; an https wallet of ours must not carry it.
    #[tokio::test]
    async fn https_wallet_has_no_client_side_rate_limiter() {
        let db = cdk_sqlite::wallet::memory::empty().await.unwrap();
        let wallet = https_wallet(
            "https://mint.example",
            CurrencyUnit::Sat,
            Arc::new(db),
            [7; 64],
            None,
        )
        .unwrap();
        assert!(!wallet.is_rate_limited());
    }

    #[test]
    fn nostr_error_mapping_pins_each_cdk_class() {
        // Pinned so a cdk upgrade that reclassifies any of these fails here (PR #1034 Cashu review).
        for (name, status) in [
            (code::BAD_REQUEST, 400),
            (code::EXPIRED, 400),
            (code::UNSUPPORTED, 404),
        ] {
            let error = named(name);
            assert!(
                matches!(error, Error::HttpError(Some(s), _) if s == status),
                "{name}: {error:?}"
            );
            assert!(error.is_definitive_failure(), "{name} must be definitive");
        }
        // A rate-limited copy leaves no replay record, so a later copy of the same request may
        // still execute: never definitive (PR #1156 review H1).
        let limited = named(code::RATE_LIMITED);
        assert!(
            matches!(limited, Error::HttpError(Some(503), _)),
            "{limited:?}"
        );
        assert!(
            !limited.is_definitive_failure(),
            "rate_limited must be ambiguous"
        );
        let internal = named(code::INTERNAL);
        assert!(
            matches!(internal, Error::HttpError(Some(500), _)),
            "{internal:?}"
        );
        assert!(!internal.is_definitive_failure(), "internal is ambiguous");
        let unknown = named("brand_new_code");
        assert!(
            matches!(unknown, Error::UnknownErrorResponse(_)),
            "{unknown:?}"
        );
        assert!(
            !unknown.is_definitive_failure(),
            "unknown codes are ambiguous"
        );
        let spent = nut(11001);
        assert!(matches!(spent, Error::TokenAlreadySpent), "{spent:?}");
        assert!(
            !spent.is_definitive_failure(),
            "cdk 0.18: an earlier copy of the same swap may have landed"
        );
        let pending = nut(11002);
        assert!(matches!(pending, Error::TokenPending), "{pending:?}");
        assert!(!pending.is_definitive_failure());
    }

    /// Field report 2026-11-16 (option 3, logging only): a relay that never connects is logged
    /// once, not per retry; a drop and a recovery are each logged once; nothing is skipped.
    #[test]
    fn mint_relay_reachability_is_logged_once_per_change() {
        use nostr_sdk::prelude::RelayStatus::*;
        let r = "wss://dead.example";
        let mut state = LinkState::New;
        let mut lines = Vec::new();
        for status in [
            Pending,
            Connecting,
            Disconnected,
            Connecting,
            Disconnected,
            Connecting,
            Connected,
            Disconnected,
            Connecting,
            Disconnected,
            Connected,
            Connected,
        ] {
            let (next, line) = link_log(state, status, r);
            state = next;
            lines.extend(line);
        }
        assert_eq!(
            lines,
            [
                format!(
                    "mint relay {r} unreachable; retrying in the background; mint requests go out on the other connected relays meanwhile"
                ),
                format!("mint relay {r} is reachable again"),
                format!(
                    "mint relay {r} disconnected; retrying in the background; mint requests go out on the other connected relays meanwhile"
                ),
                format!("mint relay {r} is reachable again"),
            ]
        );
        // A relay that connects at once is never logged.
        let (state, line) = link_log(LinkState::New, Connected, r);
        assert_eq!((state, line), (LinkState::Up, None));
    }

    #[tokio::test]
    async fn nostr_oversized_request_is_a_definitive_413_before_any_relay() {
        let connector = NostrMintConnector::new(
            &MintUrl::from_str(&format!("nostr://{G_NPUB}")).unwrap(),
            vec!["ws://127.0.0.1:1".to_owned()],
        )
        .unwrap();
        let started = Instant::now();
        let error = connector
            .call_raw(op::SWAP, Value::String("x".repeat(MAX_PLAINTEXT_BYTES)))
            .await
            .expect_err("oversized");
        assert!(matches!(error, Error::HttpError(Some(413), _)), "{error:?}");
        assert!(error.is_definitive_failure());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "refused before connecting"
        );
    }

    #[tokio::test]
    async fn diagnostics_lifecycle_lag_and_connection_generation_are_explicit() {
        use nostr_sdk::prelude::RelayStatus;
        let connector = NostrMintConnector::new(
            &MintUrl::from_str(&format!("nostr://{G_NPUB}")).unwrap(),
            vec!["ws://127.0.0.1:1".into()],
        )
        .unwrap()
        .with_timing(
            Duration::from_millis(2),
            Duration::from_secs(1),
            Duration::from_millis(1),
        );
        let (_, mut observation) = connector.call_observed(op::INFO, Value::Null).await;
        let (tx, rx) = tokio::sync::broadcast::channel(1);
        let url = "ws://127.0.0.1:1".to_owned();
        let mut receivers = vec![(url.clone(), rx)];
        tx.send(RelayNotification::Authenticated).unwrap();
        tx.send(RelayNotification::AuthenticationFailed).unwrap();
        collect_lifecycle(&mut receivers, &mut observation);
        assert!(observation.evidence_lost);
        assert_eq!(observation.relays[&url].auth, "failed");
        tx.send(RelayNotification::RelayStatus {
            status: RelayStatus::Connected,
        })
        .unwrap();
        collect_lifecycle(&mut receivers, &mut observation);
        tx.send(RelayNotification::Authenticated).unwrap();
        collect_lifecycle(&mut receivers, &mut observation);
        assert_eq!(observation.relays[&url].auth_generation, Some(1));
        tx.send(RelayNotification::RelayStatus {
            status: RelayStatus::Disconnected,
        })
        .unwrap();
        collect_lifecycle(&mut receivers, &mut observation);
        assert_eq!(observation.relays[&url].auth, "unknown");
        assert_eq!(observation.relays[&url].auth_generation, None);
        tx.send(RelayNotification::RelayStatus {
            status: RelayStatus::Connected,
        })
        .unwrap();
        collect_lifecycle(&mut receivers, &mut observation);
        assert_eq!(observation.relays[&url].connection_generation, 2);
        assert_eq!(reason_category("blocked: secret\u{001b}[31m"), "policy");
    }

    /// Review r1 H5: on a runtime that is shutting down, `spawn` drops the task (and runs its
    /// destructor) before returning. Registering a shared connection there must neither deadlock
    /// on the pool lock nor leave the dead runtime's connection behind.
    #[test]
    fn shared_connection_on_a_shutting_down_runtime_neither_deadlocks_nor_leaks() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let id = handle.id();
        runtime.shutdown_background();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let connector = NostrMintConnector::new(
                &MintUrl::from_str(&format!("nostr://{G_NPUB}")).unwrap(),
                vec!["ws://127.0.0.1:1".into()],
            )
            .unwrap()
            .with_identity(Keys::generate())
            .with_persistent_connections();
            // Timers on a shut-down runtime panic; only returning at all matters here.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handle.block_on(connector.call_observed(op::INFO, Value::Null))
            }));
            let _ = done.send(());
        });
        finished
            .recv_timeout(Duration::from_secs(10))
            .expect("deadlocked registering a shared connection");
        assert!(!lock(&POOL).keys().any(|key| key.runtime == id));
    }

    /// A relay that accepts TCP and never answers the websocket handshake, so the SDK stays
    /// `Connecting` until `close` is sent; then every held socket closes and the handshake fails.
    async fn closable_black_hole() -> (String, tokio::sync::oneshot::Sender<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (close, closed) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let mut held = Vec::new();
            tokio::select! {
                _ = async {
                    while let Ok((socket, _)) = listener.accept().await {
                        held.push(socket);
                    }
                } => {}
                _ = closed => {}
            }
        });
        (url, close)
    }

    /// One relay with its own [`RelayLink`] and [`watch_link`], as a shared connection has.
    async fn watched(url: &str) -> (Client, Relay, Arc<AtomicBool>) {
        let client = Client::new(Keys::generate());
        client.add_relay(url).await.unwrap();
        let relay = client.relays().await.into_values().next().unwrap();
        let retired = Arc::new(AtomicBool::new(false));
        let link = Arc::new(Mutex::new(RelayLink::new(
            url.to_owned(),
            relay.clone(),
            retired.clone(),
        )));
        tokio::spawn(watch_link(relay.notifications(), link));
        (client, relay, retired)
    }

    /// Review r2 H1: a shared relay that leaves `Connected` with messages still queued would send
    /// them on its next socket, after the requests that queued them returned and maybe after
    /// their `exp`. [`watch_link`] shuts it down on the status change, well before the SDK's
    /// >= 7 s reconnect, and retires the connection. A relay that drops with nothing queued is
    /// left to reconnect: a request still waiting on it needs the next socket.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_relay_down_with_queued_messages_is_shut_down_and_retires_the_connection() {
        use nostr_sdk::prelude::RelayStatus;
        let (url, close) = closable_black_hole().await;
        let (_queued_client, queued, queued_retired) = watched(&url).await;
        let (_idle_client, idle, idle_retired) = watched(&url).await;
        queued.connect();
        idle.connect();
        let started = Instant::now();
        while queued.status() != RelayStatus::Connecting || idle.status() != RelayStatus::Connecting
        {
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "never connecting"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Queued and never written: the socket's writer only runs once the handshake completes.
        queued
            .send_msg(ClientMessage::close(SubscriptionId::generate()))
            .unwrap();
        assert_eq!(queued.queue(), 1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = close.send(());

        let dropped = Instant::now();
        while queued.status() != RelayStatus::Terminated || !queued_retired.load(Ordering::SeqCst) {
            assert!(
                dropped.elapsed() < Duration::from_secs(3),
                "a relay down with {} queued message(s) was left to reconnect: {:?}",
                queued.queue(),
                queued.status()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        while idle.status() == RelayStatus::Connecting {
            assert!(
                dropped.elapsed() < Duration::from_secs(3),
                "idle relay never dropped"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !idle_retired.load(Ordering::SeqCst),
            "a relay down with nothing queued retired its connection"
        );
        assert_ne!(idle.status(), RelayStatus::Terminated);
    }

    /// Review r2 M2: once every relay of a shared connection is shut down (another request
    /// retired it), none can reconnect or carry a reply, so a request waiting on it ends at once,
    /// ambiguously, instead of waiting out its window.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_ends_at_once_when_every_shared_relay_is_shut_down() {
        use nostr_relay_builder::prelude::{LocalRelay, RelayBuilder};
        let local = crate::test_relay::start_default().await;
        let identity = Keys::generate();
        // No mint listens for G_NPUB: only the shutdown can end the request before its window.
        let connector = NostrMintConnector::new(
            &MintUrl::from_str(&format!("nostr://{G_NPUB}")).unwrap(),
            vec![local.url().await.to_string()],
        )
        .unwrap()
        .with_timing(
            Duration::from_secs(10),
            Duration::from_secs(60),
            Duration::from_secs(3),
        )
        .with_identity(identity.clone())
        .with_persistent_connections();
        let call = tokio::spawn({
            let connector = connector.clone();
            async move { connector.call_observed(op::INFO, Value::Null).await }
        });

        let signer = identity.public_key().to_hex();
        let started = Instant::now();
        let pooled = loop {
            let found = lock(&POOL)
                .iter()
                .find(|(key, _)| key.signer == signer)
                .and_then(|(_, slot)| slot.conn.clone());
            if let Some(pooled) = found {
                break pooled;
            }
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "no shared connection"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let relays = pooled.client.relays().await;
        while !relays.values().all(|r| r.is_connected()) {
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "never connected"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The request is out and waiting for its reply.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!call.is_finished());

        let shut = Instant::now();
        for relay in relays.values() {
            relay.disconnect();
        }
        let (result, obs) = call.await.unwrap();
        let error = result.expect_err("nobody answers");
        assert!(
            matches!(&error, Error::HttpError(None, m) if m.contains("all relays closed")),
            "{error:?} {obs:?}"
        );
        assert!(!error.is_definitive_failure(), "{error:?}");
        assert!(
            shut.elapsed() < Duration::from_secs(2),
            "waited {:?} after every relay was shut down: {obs:?}",
            shut.elapsed()
        );
        drop(pooled);
    }

    #[test]
    fn observed_request_future_is_bounded() {
        let connector = NostrMintConnector::new(
            &MintUrl::from_str(&format!("nostr://{G_NPUB}")).unwrap(),
            vec!["ws://127.0.0.1:1".into()],
        )
        .unwrap();
        let request = connector.call_observed(op::INFO, Value::Null);
        let size = std::mem::size_of_val(&request);
        assert!(
            size < 4096,
            "observed request future occupies {size} bytes on callers' stacks"
        );
    }

    #[test]
    fn nostr_request_exp_is_never_later_than_the_wait() {
        // Start 0.2s into a second: the wait ends at …030.2, exp = …030, and the mint refuses from
        // that second on — before the connector gives up.
        assert_eq!(
            request_exp(1_000_000_200, Duration::from_secs(30)),
            1_000_030
        );
        assert_eq!(
            request_exp(1_000_000_999, Duration::from_millis(1_500)),
            1_000_002
        );
        for start in [
            1_000_000_000u64,
            1_000_000_001,
            1_000_000_500,
            1_000_000_999,
        ] {
            for window_ms in [1u64, 999, 1_000, 1_500, 30_000] {
                let exp = request_exp(start, Duration::from_millis(window_ms));
                assert!(exp * 1000 <= start + window_ms, "exp past the wait");
                assert!(
                    (exp + 1) * 1000 > start + window_ms,
                    "exp is the latest safe second"
                );
            }
        }
    }
}
