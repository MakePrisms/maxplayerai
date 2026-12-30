//! The buyer's one long-lived relay connection.
//!
//! Every buyer write rides this single authenticated socket, and the delivery watcher's
//! subscriptions will ride it too. Before it, the buyer had no persistent relay presence at all:
//! each publish, each `has_award`, each job-view fetch built a fresh `Client` (fresh
//! `MemoryDatabase`, fresh WebSocket, fresh NIP-42 handshake), did one thing, and disconnected —
//! which also made `get_job(wait_for=…)` a reconnect-per-iteration poll where a subscription is the
//! correct primitive (#175).
//!
//! ## Why an actor, and not a shared `Client`
//!
//! The money write does not run on the daemon's runtime. `CdkPaymentEffects` builds a
//! `new_current_thread` runtime on its own OS thread and awaits the payment gift-wrap there, so a
//! `Client` owned by the daemon's multi-thread runtime cannot simply be handed to it. Channels
//! cross runtimes; `Client`s do not. So the client lives in one task on the daemon runtime and
//! every caller reaches it through [`RelayHandle`] — plain `mpsc` + `oneshot`, runtime-agnostic.
//!
//! Both legs of that round-trip are bounded, for the same reason the signer's are: a timer-less
//! await is the one thing that can park a caller permanently and silently, and this handle is
//! reached from tasks that also own the trade loop. An unbounded write actor would reintroduce the
//! signer-park class at a brand-new site.
//!
//! ## What this layer does NOT do
//!
//! It does not retry an `auth-required:` rejection. `Relay::send_event` already waits for
//! authentication and resends (`nostr-relay-pool` `relay/mod.rs:434-470`), bounded by
//! `WAIT_FOR_AUTHENTICATION_TIMEOUT` + `WAIT_FOR_OK_TIMEOUT`. Layering our own retry on top would
//! make ours the third publish of the same event and blur which failure the caller sees.
//!
//! That SDK resend is, however, silently conditional on `is_auto_authentication_enabled() &&
//! has_signer()` — nothing errors or logs if either goes false. So [`spawn`] sets
//! `automatic_authentication(true)` explicitly as a drift guard, and a tooth pins the contract
//! itself: a write refused with `auth-required:` must still land once auth completes.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use nostr_sdk::prelude::{
    Client, Event, EventId, Filter, Keys, Kind, Relay, RelayOptions, RelayPoolNotification,
    RelayUrl, SubscriptionId,
};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::private_content::history_wire::WireHistory;
use crate::relay_auth::{self, AuthWait};

/// How long to wait for the socket and for the NIP-42 handshake on it.
const CONNECT_WAIT: Duration = Duration::from_secs(20);

/// Outer bound on one publish.
///
/// Sized to sit ABOVE the SDK's own worst case rather than to cut it short: a first `OK` wait
/// (`WAIT_FOR_OK_TIMEOUT`, 10s) + an `auth-required:` re-auth (`WAIT_FOR_AUTHENTICATION_TIMEOUT`,
/// 7s) + the resend's `OK` wait (10s) = 27s of legitimate work. A tighter bound here would abandon
/// writes the SDK was about to land, and on the money path that manufactures exactly the ambiguity
/// (sent? not sent?) this daemon exists to avoid. It is a liveness backstop, not a latency budget.
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(45);

/// How long the liveness probe waits for its `EOSE`. A `limit(0)` REQ is answered in milliseconds
/// by a healthy relay.
const LIVENESS_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Bound on one round-trip to the relay actor.
///
/// Strictly greater than [`PUBLISH_TIMEOUT`]: if the handle gave up first, the actor would still be
/// completing the write while the caller had already been told it failed — the reply would land in
/// a dropped channel and a possibly-accepted write would be reported as a failure. The handle bound
/// exists to catch an actor that is GONE, not to race the work it was asked to do.
const RELAY_CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Stable id for the liveness REQ, so a relay `CLOSED` names it.
const LIVENESS_PROBE_SUB_ID: &str = "maxplayer-buyer-liveness";

/// Stable id for the buyer's job-event REQ, so a relay `CLOSED` names which subscription died.
const JOB_EVENTS_SUB_ID: &str = "maxplayer-buyer-jobs";

/// Depth of the fan-out channel carrying job events to waiters. A waiter that falls behind sees
/// `Lagged`, which is a re-check signal and NOT an error — see [`RelayHandle::subscribe_events`].
const JOB_EVENT_CHANNEL_DEPTH: usize = 256;

/// How many forwarded job events [`forward_job_events`] remembers, to forward each one once.
const FORWARDED_EVENTS_KEPT: usize = 8192;

/// The longest the shared connection may take to answer a job view's offer read before the view
/// dials its own connection. A healthy relay answers in well under 100 ms. The time spent here
/// comes out of the view's own budget, so it is also capped at a third of that budget.
const SHARED_OFFER_WAIT: Duration = Duration::from_secs(2);

/// Reads over the daemon's one long-lived connection, so a job view needs no dial and no sign-in
/// of its own (#175).
///
/// Reads do not go through the actor's command queue: a publish may hold that queue for
/// [`PUBLISH_TIMEOUT`]. Each read opens its own subscription id instead, so reads run beside
/// writes and beside each other. Use it only on the daemon's runtime, which owns the client.
#[derive(Clone)]
pub(crate) struct SharedReads {
    relay: Relay,
    wire: WireHistory,
}

impl SharedReads {
    pub(crate) fn relay(&self) -> &Relay {
        &self.relay
    }

    pub(crate) fn wire(&self) -> &WireHistory {
        &self.wire
    }

    /// The v2 offer `offer_id`, if this connection returns it promptly.
    ///
    /// `None` proves NOTHING. The connection may be down, or connected but dead, or the relay may
    /// not hold the offer, or it is a legacy offer. The caller then reads on a connection of its
    /// own, which stays the only path that may certify an offer absent (#602).
    pub(crate) async fn v2_offer(
        &self,
        offer_id: EventId,
        filter: Filter,
        budget: Duration,
    ) -> Option<Event> {
        if !self.relay.is_connected() {
            return None;
        }
        let read = crate::seller_node::stored_read::read_stored(
            &self.relay,
            vec![filter],
            SHARED_OFFER_WAIT.min(budget / 3),
        )
        .await;
        if let crate::seller_node::stored_read::StoredRead::Incomplete { reason, .. } = &read {
            crate::opline!(
                "buyer offer-read job={offer_id}: the shared connection did not answer ({}); \
                 dialling a separate one",
                crate::gateway::log_safe_text(reason)
            );
            return None;
        }
        read.into_events().into_iter().find(|event| {
            event.id == offer_id
                && crate::private_content::public_v2::value(event, "v") == Ok(Some("2"))
        })
    }
}

enum Command {
    Publish {
        event: Box<Event>,
        reply: oneshot::Sender<Result<PublishReceipt, PublishError>>,
    },
    /// Ask the relay to serve one trivial REQ on the CURRENT session.
    Probe {
        reply: oneshot::Sender<bool>,
    },
}

/// A write the relay accepted.
#[derive(Debug, Clone)]
pub struct PublishReceipt {
    pub event_id: String,
    pub relay: String,
}

/// A write that did not land. Never conflated with success: an empty accepted-set is a failure
/// here, so a caller can only read "published" from a relay that actually said so.
#[derive(Debug, Clone)]
pub enum PublishError {
    /// The relay answered and refused. Carries the relay's own reason verbatim.
    Refused(String),
    /// The write did not complete within [`PUBLISH_TIMEOUT`]: no answer, so the relay never said it
    /// examined the event. Carries the relay's refusal of this connection's sign-in when one was
    /// seen (#1228), for the message only: it is a fact about the session, not a refusal of the
    /// event, so it never turns the timeout into [`Self::Refused`].
    TimedOut(Option<String>),
    /// The write could not be attempted (relay not added, bad url, database error).
    Transport(String),
}

impl std::fmt::Display for PublishError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(reason) => write!(
                formatter,
                "{}",
                crate::relay_refusal::with_hint(format!("relay refused the write: {reason}"))
            ),
            Self::TimedOut(None) => write!(
                formatter,
                "relay write did not complete within {PUBLISH_TIMEOUT:?}"
            ),
            Self::TimedOut(Some(refusal)) => write!(
                formatter,
                "{}",
                crate::relay_refusal::with_hint(crate::relay_refusal::annotate_refused_sign_in(
                    &format!("relay write did not complete within {PUBLISH_TIMEOUT:?}"),
                    Some(refusal),
                ))
            ),
            Self::Transport(error) => write!(formatter, "relay write could not be sent: {error}"),
        }
    }
}

impl std::error::Error for PublishError {}

/// The relay actor exited, or failed to answer within [`RELAY_CALL_TIMEOUT`]. Names the call and
/// the leg so an operator sees which round-trip stalled.
#[derive(Debug)]
pub struct RelayActorGone {
    call: &'static str,
    cause: &'static str,
}

impl std::fmt::Display for RelayActorGone {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "relay round-trip `{}` did not complete: {}",
            self.call, self.cause
        )
    }
}

impl std::error::Error for RelayActorGone {}

/// The relay connection could not be brought up at all.
#[derive(Debug)]
pub struct RelayBootError(pub String);

impl std::fmt::Display for RelayBootError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl std::error::Error for RelayBootError {}

/// A cheap, cloneable handle to the relay actor. Safe to hold from any runtime.
#[derive(Clone)]
pub struct RelayHandle {
    tx: mpsc::Sender<Command>,
    relay_url: String,
    events: broadcast::Sender<Arc<Event>>,
    /// `None` only for a handle with no connection behind it (tests).
    reads: Option<SharedReads>,
}

impl RelayHandle {
    /// Reads over this connection. See [`SharedReads`].
    pub(crate) fn reads(&self) -> Option<&SharedReads> {
        self.reads.as_ref()
    }

    /// The relay this buyer is bound to.
    pub fn relay_url(&self) -> &str {
        &self.relay_url
    }

    /// Live seller-authored events for this buyer's jobs (claims, results, feedback).
    ///
    /// Synchronous and cheap by design — no round-trip to the actor. That matters because a waiter
    /// MUST subscribe BEFORE it does its catch-up fetch: an event landing in the gap between the
    /// fetch and the subscribe is gone, and the waiter then sleeps until its deadline holding a
    /// view that was already stale when it read it. Making this a plain call keeps the correct
    /// order the natural one to write.
    ///
    /// `RecvError::Lagged` is NOT an error. It means this receiver fell behind and events were
    /// dropped for it — i.e. *something happened*. A waiter must treat it as a re-check signal;
    /// treating it as a failure turns a busy relay into spurious timeouts.
    pub fn subscribe_events(&self) -> broadcast::Receiver<Arc<Event>> {
        self.events.subscribe()
    }

    /// Send one command and await its reply, with BOTH legs bounded — see the module doc.
    async fn round_trip<T>(
        &self,
        call: &'static str,
        command: Command,
        rx: oneshot::Receiver<T>,
    ) -> Result<T, RelayActorGone> {
        match tokio::time::timeout(RELAY_CALL_TIMEOUT, self.tx.send(command)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                return Err(RelayActorGone {
                    call,
                    cause: "actor exited",
                })
            }
            Err(_) => {
                return Err(RelayActorGone {
                    call,
                    cause: "queue stayed full (actor not draining)",
                })
            }
        }
        match tokio::time::timeout(RELAY_CALL_TIMEOUT, rx).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err(RelayActorGone {
                call,
                cause: "actor dropped the reply",
            }),
            Err(_) => Err(RelayActorGone {
                call,
                cause: "actor never answered",
            }),
        }
    }

    /// Publish one signed event on the buyer's authenticated session.
    pub async fn publish(&self, event: Event) -> Result<Result<PublishReceipt, PublishError>, RelayActorGone> {
        let (reply, rx) = oneshot::channel();
        self.round_trip(
            "publish",
            Command::Publish {
                event: Box::new(event),
                reply,
            },
            rx,
        )
        .await
    }

    /// True when the relay is serving OUR subscriptions on THIS authenticated session.
    pub async fn probe(&self) -> Result<bool, RelayActorGone> {
        let (reply, rx) = oneshot::channel();
        self.round_trip("probe", Command::Probe { reply }, rx).await
    }
}

/// Register the buyer's relay and spawn the actor that owns the session.
///
/// Returns as soon as the relay is REGISTERED — it does not wait for the socket or the handshake.
/// That is load-bearing, not an optimisation: the daemon binds its Unix socket after bootstrap, and
/// `maxplayer`'s connect-or-spawn gives a cold daemon only `SPAWN_READY_TIMEOUT` (10s) to appear
/// (`crates/maxplayer/src/daemon.rs:21`). Waiting here for a handshake bounded at 20s would let an
/// unreachable — or merely lazily-challenging — relay push the socket past that deadline, and every
/// MCP call would report a daemon that failed to start while it was in fact coming up fine.
///
/// So the session is brought up by the actor as its FIRST action, before it serves any command: the
/// daemon is responsive immediately, and a caller that publishes during boot simply queues behind
/// the handshake rather than racing it.
///
/// A relay that cannot be reached is NOT fatal — the daemon must serve `status` with the network
/// down. Only a malformed url or a relay the pool refuses to register fails here; those are
/// configuration errors, not weather.
pub async fn spawn(keys: Keys, relay_url: &str) -> Result<RelayHandle, RelayBootError> {
    // `relay_transport`'s client plus the frame ledger that a complete history read needs, so job
    // views can be read over this connection too ([`SharedReads`]).
    let (client, wire) = WireHistory::client(&keys);
    // Explicit, not inherited. The SDK's `auth-required:` resend is conditional on this being
    // true, and it fails SILENTLY if it is not — see the module doc.
    client.automatic_authentication(true);
    client
        .pool()
        .add_relay(relay_url, RelayOptions::default().reconnect(true))
        .await
        .map_err(|error| RelayBootError(format!("buyer relay add_relay: {error}")))?;
    let parsed = RelayUrl::parse(relay_url)
        .map_err(|error| RelayBootError(format!("buyer relay url: {error}")))?;
    let relay = client
        .relays()
        .await
        .get(&parsed)
        .cloned()
        .ok_or_else(|| RelayBootError("buyer relay missing after add_relay".into()))?;

    let public_key = keys.public_key();
    let (tx, mut rx) = mpsc::channel::<Command>(64);
    let (events, _) = broadcast::channel::<Arc<Event>>(JOB_EVENT_CHANNEL_DEPTH);
    let owned_url = relay_url.to_owned();
    let reads = SharedReads {
        relay: relay.clone(),
        wire,
    };

    // The session task: bring the socket up, subscribe, then FAN OUT events for the rest of its
    // life. Commands are served by a sibling task rather than this one, because a publish may
    // legitimately occupy PUBLISH_TIMEOUT — and if that ran here, no job event would be forwarded
    // for the duration. A delivery arriving during a slow write would reach waiters late or, past
    // the channel depth, not at all.
    let command_client = client.clone();
    let event_sender = events.clone();
    // #1228: taken before the actor connects, so a sign-in the relay refuses on the first socket
    // is kept and every refused write names it. Tracked in the background: the daemon's job-event
    // traffic would otherwise lag a receiver that is only read when a write fails.
    let sign_in = Arc::new(relay_auth::SignInWatch::new(&relay));
    sign_in.track(&relay, |refusal| {
        crate::opline!(
            "buyer relay: the relay refused this key's NIP-42 sign-in ({refusal}); offers, awards \
             and replies will not be accepted{}",
            if crate::relay_refusal::is_registration_refusal(refusal) {
                format!(" ({})", crate::relay_refusal::LINK_HINT)
            } else {
                String::new()
            }
        )
    });
    let command_sign_in = sign_in.clone();
    tokio::spawn(async move {
        connect_and_authenticate(&client, &relay, "boot").await;
        // AFTER auth, never before: an unauthenticated `#p` REQ can be CLOSED with `restricted:`,
        // which nostr-sdk treats as Remove — the subscription is dropped and no later
        // `resubscribe()` brings it back. Ordering here is the difference between a live
        // subscription and a permanently deaf one that still looks connected.
        subscribe_job_events(&client, public_key).await;

        tokio::spawn(async move {
            while let Some(command) = rx.recv().await {
                match command {
                    Command::Publish { event, reply } => {
                        let _ =
                            reply.send(
                            publish_bounded(
                                &command_client,
                                &owned_url,
                                &event,
                                Some(&command_sign_in),
                            )
                            .await,
                        );
                    }
                    Command::Probe { reply } => {
                        let _ = reply.send(
                            probe_relay_serves_our_reqs(
                                &command_client,
                                public_key,
                                LIVENESS_PROBE_TIMEOUT,
                            )
                            .await,
                        );
                    }
                }
            }
        });

        forward_job_events(&client, event_sender).await;
    });

    Ok(RelayHandle {
        tx,
        relay_url: relay_url.to_owned(),
        events,
        reads: Some(reads),
    })
}

/// Subscribe to every seller-authored event addressed to this buyer.
///
/// ONE STATIC FILTER covers every job this buyer has or will ever have, because claims, results and
/// feedback all `p`-tag the buyer (`gateway::claim_draft` / `result_draft` / `error_draft`). So
/// there is no per-job subscription to open when a job is posted, none to close when it settles,
/// and no filter to rebuild on reconnect — a dynamic `#e`-list would be a subscription-lifecycle
/// problem taken on for no benefit.
///
/// The `#t=maxplayer` guard keeps a foreign event squatting these kinds from ever being delivered.
async fn subscribe_job_events(client: &Client, buyer_pubkey: nostr_sdk::PublicKey) {
    let filter = Filter::new()
        .kinds([
            Kind::Custom(crate::kinds::JOB_CLAIM_KIND),
            Kind::Custom(crate::kinds::JOB_RESULT_KIND),
            Kind::Custom(crate::kinds::JOB_FEEDBACK_KIND),
        ])
        .hashtag(crate::gateway::MAXPLAYER_TAG)
        .pubkey(buyer_pubkey);
    if let Err(error) = client
        .subscribe_with_id(SubscriptionId::new(JOB_EVENTS_SUB_ID), filter, None)
        .await
    {
        crate::opline!(
            "buyer relay: job-event subscription could not be opened ({error}); waiters fall back \
             to their safety re-check until a reconnect restores it"
        );
    }
}

/// Fan out job events to every waiter for the life of the session.
///
/// Nothing here interprets an event: an arrival means only "something changed for some job", and
/// the waiter re-reads the authoritative view. The subscription is the WAKE; the fetch is the TRUTH.
/// Assembling a view from this stream would duplicate view-assembly and force us to trust a stream
/// that may be partial.
///
/// No own-echo hazard exists on this path and it must stay that way: every kind here is
/// SELLER-authored, so the buyer never needs to observe its own event — which a single client
/// cannot do anyway. A future "did my own publish land" check must NOT be built on this stream.
///
/// It listens on the MESSAGE lane, not the SDK's event lane. The event lane announces an event only
/// the first time this CLIENT sees it, on any subscription, and job views are read over this same
/// client ([`SharedReads`]): a view that read a claim before its live copy arrived would silence
/// the wake for every other waiter. The message lane carries every copy, so this function does the
/// two things the event lane did: it drops frames that do not verify, and forwards each event once.
async fn forward_job_events(client: &Client, events: broadcast::Sender<Arc<Event>>) {
    let mut notifications = client.notifications();
    let mut forwarded = ForwardedEvents::default();
    loop {
        match notifications.recv().await {
            Ok(RelayPoolNotification::Message {
                message: nostr_sdk::RelayMessage::Closed { subscription_id, message },
                ..
            }) if subscription_id.to_string() == JOB_EVENTS_SUB_ID => {
                // A CLOSED while the socket is up is the silent-deafness case: connected, and
                // serving nothing. Name it — a waiter's safety re-check will carry the load until
                // a reconnect re-subscribes, but an operator needs to see why waits got slow.
                crate::opline!(
                    "buyer relay: the relay CLOSED our job-event subscription ({message}); waits \
                     degrade to the safety re-check until a reconnect re-subscribes"
                );
            }
            Ok(RelayPoolNotification::Message {
                message: nostr_sdk::RelayMessage::Event { subscription_id, event },
                ..
            }) if subscription_id.as_str() == JOB_EVENTS_SUB_ID => {
                // Verify BEFORE the id is remembered: a same-id twin must not hide the real event.
                if !forwarded.contains(&event.id) && event.verify().is_ok() {
                    forwarded.insert(event.id);
                    // A send failure means only that nobody is waiting right now — not a fault.
                    let _ = events.send(Arc::new(event.into_owned()));
                }
            }
            Ok(_) => continue,
            // The notification stream ending means the pool is gone; so is this session.
            Err(broadcast::error::RecvError::Closed) => return,
            // We fell behind the relay. We cannot know what we missed, so say so: every waiter's
            // safety re-check is what recovers the state we dropped.
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                crate::opline!(
                    "buyer relay: fell behind the relay notification stream, {missed} dropped; \
                     waiters recover via their safety re-check"
                );
            }
        }
    }
}

/// The ids of the last [`FORWARDED_EVENTS_KEPT`] forwarded job events. A repeat past that window
/// only costs a waiter one extra look: a wake is never evidence.
#[derive(Default)]
struct ForwardedEvents {
    ids: HashSet<EventId>,
    order: VecDeque<EventId>,
}

impl ForwardedEvents {
    fn contains(&self, id: &EventId) -> bool {
        self.ids.contains(id)
    }

    fn insert(&mut self, id: EventId) {
        if self.ids.insert(id) {
            self.order.push_back(id);
            if self.order.len() > FORWARDED_EVENTS_KEPT {
                if let Some(oldest) = self.order.pop_front() {
                    self.ids.remove(&oldest);
                }
            }
        }
    }
}

/// Bring the session up on a socket that is not yet connected, and report the handshake.
///
/// The notification receiver is taken BEFORE `connect` because `Authenticated` is emitted once and
/// is not re-emitted — subscribing after the connect can miss it entirely on a fast relay.
async fn connect_and_authenticate(
    client: &Client,
    relay: &nostr_sdk::prelude::Relay,
    phase: &str,
) {
    let mut relay_notifications = relay.notifications();
    client.connect().await;
    client.wait_for_connection(CONNECT_WAIT).await;
    report_auth_wait(
        phase,
        relay_auth::wait_for_nip42_auth(&mut relay_notifications, CONNECT_WAIT).await,
    );
}

/// Log the NIP-42 outcome. UNCONDITIONAL and named: a degraded session is an operator signal, and
/// a path that is silent in its uninteresting case is invisible in its interesting one.
fn report_auth_wait(phase: &str, outcome: Result<AuthWait, relay_auth::RelayAuthError>) {
    match outcome {
        Ok(AuthWait::Authenticated) => {
            crate::opline!("buyer relay [{phase}]: NIP-42 authenticated");
        }
        Ok(AuthWait::NoChallenge) => {
            crate::opline!(
                "buyer relay [{phase}] DEGRADED: no NIP-42 challenge within {CONNECT_WAIT:?}; \
                 proceeding unauthenticated. An auth-gated write will be refused once with \
                 `auth-required:` and resent by the SDK after the challenge lands."
            );
        }
        Err(error) => {
            crate::opline!(
                "buyer relay [{phase}] DEGRADED: NIP-42 did not complete ({error}); writes may be \
                 refused until a reconnect re-authenticates"
            );
        }
    }
}

/// One publish, bounded, with the relay's own answer preserved.
///
/// An empty accepted-set is a FAILURE, never a quiet success — the caller must not be able to read
/// "published" out of a relay that never said so.
async fn publish_bounded(
    client: &Client,
    relay_url: &str,
    event: &Event,
    sign_in: Option<&relay_auth::SignInWatch>,
) -> Result<PublishReceipt, PublishError> {
    let sent = tokio::time::timeout(PUBLISH_TIMEOUT, client.send_event_to([relay_url], event)).await;
    let output = match sent {
        Err(_) => return Err(timed_out(sign_in.and_then(|watch| watch.refusal()))),
        Ok(Err(error)) => return Err(PublishError::Transport(error.to_string())),
        Ok(Ok(output)) => output,
    };
    if output.success.is_empty() {
        let reason = relay_auth::failed_reasons(&output, sign_in);
        return Err(PublishError::Refused(if reason.is_empty() {
            "no relay accepted the write and none gave a reason".to_owned()
        } else {
            reason
        }));
    }
    Ok(PublishReceipt {
        event_id: output.val.to_string(),
        relay: relay_url.to_owned(),
    })
}

/// A publish with no answer. #1228: it names a refused sign-in when one was seen, but stays
/// [`PublishError::TimedOut`] (advisor round 1): no `OK` came, so the event was never examined.
fn timed_out(sign_in_refusal: Option<String>) -> PublishError {
    PublishError::TimedOut(sign_in_refusal)
}

/// Ask the relay to serve one trivial REQ on the CURRENT session and wait for its `EOSE`.
///
/// The `EOSE` is a RESPONSE the relay OWES us for a request we made, which is the whole point: a
/// broadcast we merely hope to receive proves nothing by its absence, because the relay may
/// legitimately decline to send it. And it must not be built on observing our own published event
/// — a single `Client` can never be delivered its own echo (the publish saves into the client's own
/// database, and the inbound handler drops anything already present), so such a probe can never
/// succeed at all.
pub(crate) async fn probe_relay_serves_our_reqs(
    client: &Client,
    buyer_pubkey: nostr_sdk::PublicKey,
    timeout: Duration,
) -> bool {
    // Receiver BEFORE the REQ — an EOSE that lands first would otherwise be missed.
    let mut notifications = client.notifications();
    let probe_id = SubscriptionId::new(LIVENESS_PROBE_SUB_ID);
    // `limit(0)` asks for zero stored events, so the relay's only work is the EOSE. Scoped to our
    // own offers so the filter is narrow and unambiguous even if it ever did match.
    let probe = Filter::new()
        .kind(Kind::Custom(crate::kinds::JOB_OFFER_KIND))
        .author(buyer_pubkey)
        .limit(0);
    if let Err(error) = client.subscribe_with_id(probe_id, probe, None).await {
        crate::opline!("buyer relay liveness probe: REQ could not be sent ({error})");
        return false;
    }
    tokio::time::timeout(timeout, async {
        loop {
            match notifications.recv().await {
                Ok(RelayPoolNotification::Message {
                    message: nostr_sdk::RelayMessage::EndOfStoredEvents(id),
                    ..
                }) if id.to_string() == LIVENESS_PROBE_SUB_ID => return true,
                Ok(_) => continue,
                // The stream ending is itself a loss of liveness.
                Err(_) => return false,
            }
        }
    })
    .await
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Email signup spec §6: a buyer write refused by the membership gate names the link command;
    /// any other refusal is shown as the relay sent it.
    #[test]
    fn a_refused_write_names_the_link_command_only_for_a_membership_refusal() {
        let refused = PublishError::Refused("restricted: not a relay member".into()).to_string();
        assert!(
            refused.starts_with("relay refused the write: restricted: not a relay member ("),
            "{refused}"
        );
        assert!(
            refused.contains("run `maxplayer account link`"),
            "{refused}"
        );
        let other = PublishError::Refused("blocked: banned".into()).to_string();
        assert_eq!(other, "relay refused the write: blocked: banned");
    }

    /// Advisor round 1, finding 2: a write with no answer is a timeout even after a refused
    /// sign-in. The refusal (and the link hint, only for a registration refusal) is in the text.
    #[test]
    fn a_timeout_after_a_refused_sign_in_stays_a_timeout_and_names_the_refusal() {
        let plain = timed_out(None);
        assert!(matches!(plain, PublishError::TimedOut(None)), "{plain:?}");
        assert_eq!(
            plain.to_string(),
            format!("relay write did not complete within {PUBLISH_TIMEOUT:?}")
        );

        let member = timed_out(Some("restricted: not a relay member".into()));
        assert!(
            matches!(member, PublishError::TimedOut(Some(_))),
            "{member:?}"
        );
        let text = member.to_string();
        assert!(
            text.starts_with("relay write did not complete within"),
            "{text}"
        );
        assert!(!text.contains("relay refused the write"), "{text}");
        assert!(
            text.contains("after the relay refused NIP-42 sign-in: restricted: not a relay member"),
            "{text}"
        );
        assert!(text.contains(crate::relay_refusal::LINK_COMMAND), "{text}");

        let banned = timed_out(Some("blocked: you are banned from this community".into()));
        assert!(
            matches!(banned, PublishError::TimedOut(Some(_))),
            "{banned:?}"
        );
        let text = banned.to_string();
        assert!(text.contains("blocked: you are banned"), "{text}");
        assert!(!text.contains(crate::relay_refusal::LINK_COMMAND), "{text}");
    }

    // TOOTH — the DEPENDENCY CONTRACT the buyer's write path rests on.
    //
    // A write refused with `auth-required:` must still land once NIP-42 completes. We do not
    // implement that resend: `Relay::send_event` does (nostr-relay-pool relay/mod.rs:434-470). But
    // it is conditional on `is_auto_authentication_enabled() && has_signer()`, and NOTHING errors or
    // logs if either goes false — a "cleanup" that drops `automatic_authentication(true)` from client
    // construction would delete the resend silently, and the symptom would surface far from that
    // diff, on the money path. So the contract is pinned here rather than assumed.
    //
    // Both arms are required, and the second is what gives the first meaning:
    //   1. built the way `spawn` builds it  ⇒ the write LANDS (proving the SDK resend carried it).
    //   2. built with auto-auth OFF         ⇒ the write is REFUSED (proving arm 1 was not just an
    //      unauthenticated relay letting everything through — i.e. that the gate is real).
    //
    // The fixture is `RelayBuilderNip42Mode::Both`, which refuses an EVENT from an unauthenticated
    // session with `MachineReadablePrefix::AuthRequired` (nostr-relay-builder local/inner.rs:420-438)
    // — the exact wire condition maxplayer-relay produces. A fixture that served writes unauthenticated
    // would make this whole test decorative.
    //
    // BITE: set `automatic_authentication(false)` in `spawn`, or bump to an SDK whose `send_event`
    // no longer resends — either way arm 1 goes red.
    //
    // Note what the explicit `automatic_authentication(true)` in `spawn` does and does not buy:
    // the SDK default is ALREADY true (`pool/options.rs:21`), so merely DELETING that line changes
    // nothing today and this tooth would stay green. It is a guard against an upstream default
    // flip and against a future caller disabling it — not against local deletion. Arm 2 is what
    // demonstrates the option is load-bearing at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_auth_required_refusal_is_resent_after_auth_and_only_when_auto_auth_is_on() {
        use nostr_relay_builder::prelude::{
            LocalRelay, RelayBuilder, RelayBuilderNip42, RelayBuilderNip42Mode,
        };
        use nostr_sdk::prelude::EventBuilder;

        let relay_fixture = crate::test_relay::start(|| RelayBuilder::default().nip42(RelayBuilderNip42 {
            mode: RelayBuilderNip42Mode::Both,
        })).await;
        let relay_url = relay_fixture.url().await.to_string();

        let buyer = Keys::generate();
        let handle = spawn(buyer.clone(), &relay_url)
            .await
            .expect("buyer relay spawn");

        let note = EventBuilder::text_note("maxplayer buyer write-path contract")
            .sign(&buyer)
            .await
            .expect("sign");
        let note_id = note.id;
        let receipt = handle
            .publish(note)
            .await
            .expect("actor answered")
            .expect("the write must land: the relay refuses it once with auth-required, and the \
                     SDK is expected to authenticate and resend it");
        assert_eq!(receipt.event_id, note_id.to_string());

        // Arm 2 — the drift case. Same fixture, same key, auto-auth OFF: the refusal must STAND.
        // Without this arm, arm 1 would still pass against a relay that never enforced anything.
        let drifted = Client::new(buyer.clone());
        drifted.automatic_authentication(false);
        drifted
            .pool()
            .add_relay(&relay_url, RelayOptions::default().reconnect(true))
            .await
            .expect("add relay");
        drifted.connect().await;
        drifted.wait_for_connection(CONNECT_WAIT).await;
        let drifted_note = EventBuilder::text_note("maxplayer buyer write-path drift arm")
            .sign(&buyer)
            .await
            .expect("sign");
        let refused = publish_bounded(&drifted, &relay_url, &drifted_note, None).await;
        assert!(
            matches!(refused, Err(PublishError::Refused(_))),
            "with automatic_authentication(false) the auth-gated write must stay refused — if this \
             passes, the fixture is not enforcing NIP-42 and arm 1 proves nothing, got {refused:?}"
        );
    }

    // TOOTH — the SECOND DEPENDENCY CONTRACT this buyer rests on: the SDK recovers our `#p`-gated
    // subscription by itself, across a relay restart.
    //
    // We do NOT re-subscribe on reconnect. We used to carry code that did (disconnect, re-auth,
    // re-assert the REQ), and it had NO production caller — so every reconnect in the field was
    // always the SDK's, and that code was only masking an unverified assumption. It is deleted, and
    // this pins the behaviour we actually stand on instead.
    //
    // What the relay really does is worth stating, because it looks like breakage in the logs: the
    // `#p`-gated REQ IS refused after a reconnect — the relay sends `CLOSED auth-required:` because
    // the pool re-issues the REQ before NIP-42 completes. The SDK then authenticates and re-asserts
    // the SAME subscription id, and because a fresh REQ also returns matching STORED events, work
    // published while we were away is delivered on recovery rather than lost.
    //
    // The event here is published to the REPLACEMENT relay with NO wait for our session to recover
    // first, so it lands while our subscription is still down. That is the field case — a relay
    // restarts, the seller delivers, and we must still see it — and it is the property a test that
    // waited for recovery before publishing would silently fail to cover.
    //
    // Arm 1 (baseline delivery before any reconnect) is the non-vacuity anchor: without it, a
    // subscription that never delivered anything at all would pass arm 2 by never being tested.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_sdk_recovers_our_job_subscription_across_a_relay_restart() {
        use nostr_relay_builder::prelude::{
            LocalRelay, RelayBuilder, RelayBuilderNip42, RelayBuilderNip42Mode,
        };
        use nostr_sdk::prelude::EventBuilder;

        // Pin a port so the replacement relay comes up at the SAME url the client will retry.
        let port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("ephemeral port");
            probe.local_addr().expect("addr").port()
        };
        let fixture = |port: u16| {
            LocalRelay::new(
                RelayBuilder::default()
                    .port(port)
                    .nip42(RelayBuilderNip42 { mode: RelayBuilderNip42Mode::Both }),
            )
        };

        let relay_one = fixture(port);
        relay_one.run().await.expect("relay one");
        let relay_url = relay_one.url().await.to_string();

        let buyer = Keys::generate();
        let handle = spawn(buyer.clone(), &relay_url).await.expect("spawn");
        let mut events = handle.subscribe_events();

        // A counterparty result event matching the buyer's static filter, from a SEPARATE key.
        let seller = Keys::generate();
        let deliver = |label: &'static str| {
            let seller = seller.clone();
            let buyer_pk = buyer.public_key();
            let url = relay_url.clone();
            async move {
                let event = EventBuilder::new(Kind::Custom(crate::kinds::JOB_RESULT_KIND), label)
                    .tags([
                        nostr_sdk::Tag::hashtag(crate::gateway::MAXPLAYER_TAG),
                        nostr_sdk::Tag::public_key(buyer_pk),
                    ])
                    .sign(&seller)
                    .await
                    .expect("sign");
                let publisher = Client::new(seller.clone());
                publisher
                    .pool()
                    .add_relay(&url, RelayOptions::default().reconnect(false))
                    .await
                    .expect("add");
                publisher.connect().await;
                publisher.wait_for_connection(CONNECT_WAIT).await;
                let sent = publisher.send_event(&event).await;
                let _ = publisher.disconnect().await;
                (event.id, sent.is_ok())
            }
        };

        // Wait for the session to actually be up before the baseline. `spawn` deliberately does not
        // wait for the handshake, and this fixture challenges LAZILY, so boot can sit in NoChallenge
        // for CONNECT_WAIT before the job subscription is opened at all.
        let mut ready = false;
        for _ in 0..30 {
            if matches!(handle.probe().await, Ok(true)) {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        assert!(ready, "the session must come up before the baseline arm means anything");

        // Baseline: delivery works BEFORE any reconnect. If this fails the probe says nothing.
        let (first_id, first_sent) = deliver("before-reconnect").await;
        let before = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(event) = events.recv().await {
                    if event.id == first_id {
                        return true;
                    }
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(first_sent, "the fixture must accept the counterparty's baseline delivery");
        assert!(
            before,
            "baseline delivery must work, or arm 2 proves nothing — a subscription that never \
             delivered would pass it by never having been exercised"
        );

        // Arm 2 — tear the relay down and bring a fresh one up on the SAME url, then publish
        // IMMEDIATELY, without waiting for our own session to recover. The delivery lands while our
        // subscription is still closed, so passing this means recovery replayed it.
        relay_one.shutdown();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let relay_two = fixture(port);
        relay_two.run().await.expect("relay two");

        let (second_id, second_sent) = deliver("during-outage").await;
        assert!(second_sent, "the fixture must accept the counterparty's delivery");
        let after = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if let Ok(event) = events.recv().await {
                    if event.id == second_id {
                        return true;
                    }
                }
            }
        })
        .await
        .unwrap_or(false);

        assert!(
            after,
            "the SDK must recover our job subscription after a relay restart and deliver work \
             published while we were away. If this fails, every reconnect silently demotes the \
             delivery watcher to its periodic sweep — deliveries still settle, but seconds become \
             minutes — and the fix is to re-assert the REQ ourselves AFTER auth completes."
        );
        relay_two.shutdown();
    }

    // TOOTH — an empty accepted-set is a FAILURE, never a quiet success.
    //
    // `send_event_to` returns `Ok(output)` even when the relay refused: the reason goes into
    // `output.failed` and `output.success` is left empty. Reading only the outer `Result` would
    // report a refused write as published — and on the money path "we think we sent it" is the
    // ambiguity that costs real sats. Covered by arm 2 above at the integration level; asserted here
    // on the classifier itself so the rule survives a refactor of the caller.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_relay_that_accepts_nothing_is_reported_as_refused() {
        use nostr_relay_builder::prelude::{
            LocalRelay, RelayBuilder, RelayBuilderNip42, RelayBuilderNip42Mode,
        };
        use nostr_sdk::prelude::EventBuilder;

        let relay_fixture = crate::test_relay::start(|| RelayBuilder::default().nip42(RelayBuilderNip42 {
            mode: RelayBuilderNip42Mode::Both,
        })).await;
        let relay_url = relay_fixture.url().await.to_string();

        let buyer = Keys::generate();
        let client = Client::new(buyer.clone());
        client.automatic_authentication(false);
        client
            .pool()
            .add_relay(&relay_url, RelayOptions::default().reconnect(true))
            .await
            .expect("add relay");
        client.connect().await;
        client.wait_for_connection(CONNECT_WAIT).await;

        let note = EventBuilder::text_note("refused")
            .sign(&buyer)
            .await
            .expect("sign");
        match publish_bounded(&client, &relay_url, &note, None).await {
            Err(PublishError::Refused(reason)) => assert!(
                !reason.is_empty(),
                "a refusal must carry the relay's own reason, or an operator cannot triage it"
            ),
            other => panic!("a refused write must not read as published, got {other:?}"),
        }
    }

    // TOOTH — `spawn` must NOT wait for the relay handshake, even when the relay is unreachable.
    //
    // The daemon binds its Unix socket after bootstrap, and connect-or-spawn gives a cold daemon
    // only SPAWN_READY_TIMEOUT (10s, crates/maxplayer/src/daemon.rs:21) to appear. If the session came
    // up inside `spawn`, an unreachable relay would hold the handshake for CONNECT_WAIT (20s), the
    // socket would miss that deadline, and EVERY MCP call would report a daemon that failed to
    // start — while it was in fact coming up fine. The failure would look like a daemon bug and the
    // cause would be a relay one layer away.
    //
    // 5s is deliberately loose: registration is sub-millisecond, and the regression it guards
    // against is 20s. Anything in between means someone moved the handshake back into `spawn`.
    //
    // BITE: await `connect_and_authenticate` inside `spawn` instead of at the top of the actor, and
    // this goes red against the dead port below.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_returns_immediately_when_the_relay_is_unreachable() {
        // Port 1 is privileged and nothing listens there; the dial cannot succeed.
        let unreachable = "ws://127.0.0.1:1";
        let handle = tokio::time::timeout(
            Duration::from_secs(5),
            spawn(Keys::generate(), unreachable),
        )
        .await
        .expect(
            "spawn must not block on the relay handshake — a daemon whose socket waits on an \
             unreachable relay misses connect-or-spawn's 10s readiness deadline",
        )
        .expect("registering an unreachable relay is not a configuration error");
        assert_eq!(handle.relay_url(), unreachable);
    }

    // TOOTH (#173 class, new site) — the relay handle's round-trip is BOUNDED.
    //
    // This handle is reached from the payment worker's runtime and from daemon tasks that own the
    // trade loop. An unbounded round-trip here would park those callers permanently and silently,
    // exactly as the signer's did — a new site for a class we already closed once, which is why it
    // is toothed at BOTH sites rather than trusted to the pattern.
    //
    // Time is paused, so the production bound elapses instantly; the OUTER timeout is what makes a
    // revert fail cleanly instead of hanging the suite.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_relay_actor_cannot_park_the_caller() {
        let (tx, mut rx) = mpsc::channel::<Command>(8);
        // The stalled actor: receive, then hold. Never answers, never drops a reply sender.
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Some(command) = rx.recv().await {
                held.push(command);
            }
        });
        let handle = RelayHandle {
            tx,
            relay_url: "wss://example.invalid".to_owned(),
            events: broadcast::channel(1).0,
            reads: None,
        };

        let outer = Duration::from_secs(600);
        for attempt in 1..=2 {
            let call = tokio::time::timeout(outer, handle.probe());
            let outcome = call.await.unwrap_or_else(|_| {
                panic!(
                    "attempt {attempt}: the relay round-trip never returned — an unbounded \
                     timer-less await here parks the calling task permanently and silently"
                )
            });
            let error = outcome.expect_err("a stalled actor cannot answer a probe");
            assert!(
                error.to_string().contains("probe") && error.to_string().contains("never answered"),
                "attempt {attempt}: the failure must NAME the call and the leg, got {error}"
            );
        }
    }
}
