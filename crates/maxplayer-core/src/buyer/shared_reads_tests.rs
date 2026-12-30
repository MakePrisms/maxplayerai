//! Job views read over the daemon's one long-lived relay connection (#175).
//!
//! The fixture relay records every frame with the number of the connection it came in on, so a test
//! can tell the daemon's shared connection from one a job view dialled for itself.
use super::relay;
use super::*;
use futures_util::{SinkExt, StreamExt};
use nostr_sdk::prelude::*;
use std::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;

/// The daemon's own job-event subscription: the connection that carries it is the shared one.
const JOBS_SUB: &str = "maxplayer-buyer-jobs";

#[derive(Default)]
struct State {
    connections: usize,
    /// `(connection, subscription id, filter)` of every REQ.
    reqs: Vec<(usize, String, Filter)>,
    /// `(connection, subscription id)` of every REQ not yet closed by the client.
    open: Vec<(usize, String)>,
    events: Vec<Event>,
    /// Hold back every claim/award/result answer until this many of them are open together.
    lists_together: usize,
    held: Vec<(usize, String, Filter)>,
    /// Never answer a REQ on this connection (connected, but dead).
    silent: Option<usize>,
    /// Never answer a claim, award or result REQ.
    hold_lists: bool,
    senders: std::collections::HashMap<usize, tokio::sync::mpsc::UnboundedSender<String>>,
}

impl State {
    fn answer(&self, connection: usize, id: &str, filter: &Filter) {
        let send = |frame: serde_json::Value| {
            let _ = self.senders[&connection].send(frame.to_string());
        };
        // The live subscription replays nothing here: a test sends its live copies itself.
        if id != JOBS_SUB && filter.limit != Some(0) {
            for event in &self.events {
                if filter.match_event(event, Default::default()) {
                    send(serde_json::json!(["EVENT", id, event]));
                }
            }
        }
        send(serde_json::json!(["EOSE", id]));
    }

    fn on_req(&mut self, connection: usize, id: String, filter: Filter) {
        self.reqs.push((connection, id.clone(), filter.clone()));
        self.open.push((connection, id.clone()));
        let list = id != JOBS_SUB && !filter.generic_tags.is_empty() && filter.ids.is_none();
        if self.silent == Some(connection) || (list && self.hold_lists) {
            return;
        }
        if list && self.lists_together > 0 {
            self.held.push((connection, id, filter));
            if self.held.len() >= self.lists_together {
                for (connection, id, filter) in std::mem::take(&mut self.held) {
                    self.answer(connection, &id, &filter);
                }
            }
            return;
        }
        self.answer(connection, &id, &filter);
    }
}

struct FrameRelay {
    url: String,
    state: Arc<Mutex<State>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FrameRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FrameRelay {
    async fn start(events: Vec<Event>) -> Self {
        let state = Arc::new(Mutex::new(State {
            events,
            ..State::default()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let shared = state.clone();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let state = shared.clone();
                connections.spawn(async move {
                    let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    let (mut sink, mut stream) = ws.split();
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
                    let _ = tx.send(serde_json::json!(["AUTH", "shared-reads"]).to_string());
                    let me = {
                        let mut state = state.lock().unwrap();
                        state.connections += 1;
                        let me = state.connections;
                        state.senders.insert(me, tx);
                        me
                    };
                    loop {
                        tokio::select! {
                            frame = rx.recv() => {
                                let Some(frame) = frame else { return };
                                if sink.send(Message::Text(frame.into())).await.is_err() { return; }
                            }
                            message = stream.next() => {
                                let Some(Ok(message)) = message else { return };
                                let Ok(text) = message.to_text() else { continue };
                                let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else { continue };
                                let mut state = state.lock().unwrap();
                                match value[0].as_str() {
                                    Some("AUTH") | Some("EVENT") => {
                                        let ok = serde_json::json!(["OK", value[1]["id"], true, ""]);
                                        let _ = state.senders[&me].send(ok.to_string());
                                    }
                                    Some("CLOSE") => {
                                        let id = value[1].as_str().unwrap().to_owned();
                                        state.open.retain(|open| *open != (me, id.clone()));
                                    }
                                    Some("REQ") => {
                                        let filter = serde_json::from_value(value[2].clone()).unwrap();
                                        state.on_req(me, value[1].as_str().unwrap().to_owned(), filter);
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                });
            }
        });
        Self { url, state, task }
    }

    /// Wait until the daemon's job subscription is open, and return its connection.
    async fn shared_connection(&self) -> usize {
        self.until("the job subscription", |state| {
            state
                .reqs
                .iter()
                .find(|(_, id, _)| id == JOBS_SUB)
                .map(|(connection, _, _)| *connection)
        })
        .await
    }

    async fn until<T>(&self, what: &str, check: impl Fn(&State) -> Option<T>) -> T {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(found) = check(&self.state.lock().unwrap()) {
                    return found;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    fn send_live(&self, connection: usize, event: &serde_json::Value) {
        let frame = serde_json::json!(["EVENT", JOBS_SUB, event]).to_string();
        self.state.lock().unwrap().senders[&connection]
            .send(frame)
            .unwrap();
    }

    /// Subscriptions still open besides the daemon's own job subscription.
    fn open_reads(state: &State) -> Vec<(usize, String)> {
        state
            .open
            .iter()
            .filter(|(_, id)| id != JOBS_SUB)
            .cloned()
            .collect()
    }
}

struct Fixture {
    relay: FrameRelay,
    _root: tempfile::TempDir,
    home: MaxplayerHome,
    buyer: Keys,
    handle: relay::RelayHandle,
    shared: usize,
    offer: Event,
    claim: Event,
    result: Event,
}

fn home_for(url: &str) -> (tempfile::TempDir, MaxplayerHome) {
    let root = tempfile::tempdir().unwrap();
    let mut home = crate::home::bootstrap(root.path()).unwrap();
    std::fs::write(&home.key_path, format!("{:064x}", 1)).unwrap();
    home.config.relay_url = url.to_owned();
    (root, home)
}

/// A delivered public v2 job on the relay, and the daemon's connection to that relay.
async fn fixture() -> Fixture {
    let (e, buyer) = crate::private_content::public_v2::tests::fixture_deadline(
        true,
        false,
        now_unix() as u64 + 600,
    );
    let relay = FrameRelay::start(vec![
        e.offer.clone(),
        e.claim.clone(),
        e.award.clone(),
        e.result.clone(),
    ])
    .await;
    let (root, home) = home_for(&relay.url);
    let handle = relay::spawn(buyer.clone(), &relay.url).await.unwrap();
    let shared = relay.shared_connection().await;
    Fixture {
        relay,
        _root: root,
        home,
        buyer,
        handle,
        shared,
        offer: e.offer,
        claim: e.claim,
        result: e.result,
    }
}

impl Fixture {
    async fn view(
        &self,
        job: &str,
        timeout: Duration,
    ) -> Result<job_lifecycle::JobView, job_lifecycle::JobLifecycleError> {
        job_lifecycle::fetch_job_view_over_async(
            &self.home,
            self.handle.reads(),
            &self.buyer,
            job,
            timeout,
            now_unix() as u64,
        )
        .await
    }
}

// The view needs no connection of its own, asks for claims, awards and results together (the relay
// answers none of them until all three are open, so a one-by-one reader times out), and leaves no
// subscription behind on a connection that never closes.
// BITE: await the three `history::fetch` calls one after the other, or pass `None` for `shared`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_view_reads_its_lists_together_on_the_shared_connection_and_closes_them() {
    let f = fixture().await;
    f.relay.state.lock().unwrap().lists_together = 3;
    let job = f.offer.id.to_hex();
    // Twice: the second read gets events this client has already seen.
    for read in 1..=2 {
        let view = f.view(&job, Duration::from_secs(5)).await.expect("view");
        assert!(view.read_confirmed && view.offer.is_some(), "read {read}");
        assert_eq!(
            (view.claims.len(), view.results.len()),
            (1, 1),
            "read {read}"
        );
    }
    assert_eq!(
        f.relay.state.lock().unwrap().connections,
        1,
        "no view may dial"
    );
    f.relay
        .until("every read to be closed", |state| {
            FrameRelay::open_reads(state).is_empty().then_some(())
        })
        .await;
}

// The RPC handler hands the daemon's connection to the view.
// BITE: pass `None` instead of `context.relay.reads()` in `get_job`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_get_job_call_reads_on_the_daemons_connection() {
    let (e, _) = crate::private_content::public_v2::tests::fixture_deadline(
        true,
        false,
        now_unix() as u64 + 600,
    );
    let relay = FrameRelay::start(vec![
        e.offer.clone(),
        e.claim.clone(),
        e.award.clone(),
        e.result.clone(),
    ])
    .await;
    let (_root, mut home) = home_for(&relay.url);
    home.config.buyer_reservation_floor.enabled = false;
    let (_lock, context, _socket) = bootstrap(home).await.unwrap();
    let shared = relay.shared_connection().await;
    let response = get_job(
        &context,
        serde_json::json!(1),
        serde_json::json!({ "job_id": e.offer.id.to_hex() }),
    )
    .await;
    let response = serde_json::to_value(&response).unwrap();
    assert!(response["error"].is_null(), "{response}");
    let state = relay.state.lock().unwrap();
    assert!(
        state
            .reqs
            .iter()
            .any(|(connection, _, filter)| *connection == shared
                && filter
                    .kinds
                    .as_ref()
                    .is_some_and(|k| k.contains(&Kind::Custom(crate::kinds::JOB_RESULT_KIND)))
                && filter.ids.is_none()
                && !filter.generic_tags.is_empty()
                && filter.limit.is_some()),
        "the results list must be read on connection {shared}: {:?}",
        state.reqs
    );
}

// A view may read an event before its live copy arrives. The live copy must still wake waiters,
// once, and a same-id twin that does not verify must neither wake anyone nor hide the real event.
// BITE: listen for `RelayPoolNotification::Event` in `forward_job_events`; or drop its verify; or
// drop `ForwardedEvents`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_a_view_already_read_still_wakes_waiters_exactly_once() {
    let f = fixture().await;
    let mut events = f.handle.subscribe_events();
    f.view(&f.offer.id.to_hex(), Duration::from_secs(5))
        .await
        .expect("view");

    let mut twin = serde_json::to_value(&f.result).unwrap();
    twin["content"] = "forged".into();
    f.relay.send_live(f.shared, &twin);
    let result = serde_json::to_value(&f.result).unwrap();
    f.relay.send_live(f.shared, &result);
    f.relay.send_live(f.shared, &result);
    f.relay
        .send_live(f.shared, &serde_json::to_value(&f.claim).unwrap());

    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the live copy must wake the waiter")
            .unwrap()
    };
    let first = next().await;
    assert_eq!(first.id, f.result.id);
    assert_eq!(
        first.content, f.result.content,
        "the twin must not be forwarded"
    );
    assert_eq!(
        next().await.id,
        f.claim.id,
        "the second copy of the result must not wake again"
    );
}

// A connection that is up but answers nothing must not take the view down with it.
// BITE: give the shared offer read the whole budget, or return its failure as the view's error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_shared_connection_falls_back_to_a_new_one_inside_the_budget() {
    let f = fixture().await;
    f.relay.state.lock().unwrap().silent = Some(f.shared);
    let started = tokio::time::Instant::now();
    let view = f
        .view(&f.offer.id.to_hex(), Duration::from_secs(5))
        .await
        .expect("view");
    assert!(view.read_confirmed && view.results.len() == 1);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(f.relay.state.lock().unwrap().connections, 2);
}

// The shared connection may never certify an offer absent (#602): the unchanged own-connection
// read, with its probe and recheck, decides.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offer_the_shared_connection_does_not_return_is_decided_on_an_own_connection() {
    let f = fixture().await;
    let missing = "a".repeat(64);
    let view = f
        .view(&missing, Duration::from_secs(5))
        .await
        .expect("view");
    assert!(view.offer.is_none() && view.read_confirmed);
    assert_eq!(f.relay.state.lock().unwrap().connections, 2);
}

// The shared connection never disconnects, so nothing else would close a cancelled read's REQs.
// BITE: remove `OpenPage`'s Drop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_view_closes_its_subscriptions_on_the_shared_connection() {
    let f = fixture().await;
    f.relay.state.lock().unwrap().hold_lists = true;
    let job = f.offer.id.to_hex();
    {
        let view = f.view(&job, Duration::from_secs(20));
        tokio::pin!(view);
        tokio::select! {
            read = &mut view => panic!("the relay holds the lists: {read:?}"),
            _ = f.relay.until("three open lists", |state| {
                let open = FrameRelay::open_reads(state);
                let lists = state.reqs.iter().filter(|(c, id, filter)| {
                    open.contains(&(*c, id.clone())) && !filter.generic_tags.is_empty() && filter.ids.is_none()
                });
                (lists.count() == 3).then_some(())
            }) => {}
        }
    }
    f.relay
        .until("the cancelled reads to be closed", |state| {
            FrameRelay::open_reads(state).is_empty().then_some(())
        })
        .await;
}
