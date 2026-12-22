//! One signed-in relay connection, shared by every conversation in a community.
use super::Result;
use futures_util::{SinkExt, StreamExt};
use nostr_sdk::prelude::Event;
use serde_json::{Value, json};
use std::{collections::HashMap, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot},
    time::{Instant, timeout},
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

pub(super) const LOST: &str = "relay disconnected";
const WAIT: Duration = Duration::from_secs(20);
const PING: Duration = Duration::from_secs(30);

pub(super) async fn send<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    msg: Value,
) -> Result<()> {
    timeout(WAIT, ws.send(Message::Text(msg.to_string().into())))
        .await
        .map_err(|_| LOST)?
        .map_err(|_| LOST)
}

pub(super) async fn receive<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
) -> Result<Value> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(&text).map_err(|_| "invalid relay message");
            }
            Some(Ok(Message::Ping(_))) => ws.flush().await.map_err(|_| LOST)?,
            Some(Ok(Message::Pong(_))) => return Ok(json!(["PONG"])),
            _ => return Err(LOST),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Sent {
    Accepted,
    Rejected,
    /// No answer. The same signed event can be sent again: the relay keeps one copy per id.
    Lost,
}

enum Command {
    Publish(Event, oneshot::Sender<Sent>),
    Fetch(Value, oneshot::Sender<Result<Vec<Event>>>),
    /// Replace a live subscription; None ends it.
    Watch(&'static str, Option<Value>),
}

#[derive(Clone)]
pub(super) struct Link(mpsc::Sender<Command>);

pub(super) struct Commands(mpsc::Receiver<Command>);

impl Link {
    pub(super) fn new() -> (Self, Commands) {
        let (tx, rx) = mpsc::channel(64);
        (Self(tx), Commands(rx))
    }

    pub(super) async fn publish(&self, event: Event) -> Sent {
        let (tx, rx) = oneshot::channel();
        if self.0.send(Command::Publish(event, tx)).await.is_err() {
            return Sent::Lost;
        }
        match timeout(WAIT, rx).await {
            Ok(Ok(sent)) => sent,
            _ => Sent::Lost,
        }
    }

    pub(super) async fn fetch(&self, filter: Value) -> Result<Vec<Event>> {
        let (tx, rx) = oneshot::channel();
        self.0
            .send(Command::Fetch(filter, tx))
            .await
            .map_err(|_| LOST)?;
        timeout(WAIT, rx)
            .await
            .map_err(|_| "relay did not answer")?
            .map_err(|_| LOST)?
    }

    pub(super) async fn watch(&self, id: &'static str, filter: Option<Value>) -> Result<()> {
        self.0
            .send(Command::Watch(id, filter))
            .await
            .map_err(|_| LOST)
    }
}

fn verified(msg: &Value) -> Option<Event> {
    let event: Event = serde_json::from_value(msg[2].clone()).ok()?;
    event.verify().is_ok().then_some(event)
}

/// Run the connection until it drops. Every event handed on has a valid signature.
pub(super) async fn drive<S: AsyncRead + AsyncWrite + Unpin>(
    mut ws: WebSocketStream<S>,
    mut commands: Commands,
    live: mpsc::Sender<Event>,
) -> &'static str {
    let mut sent: HashMap<String, oneshot::Sender<Sent>> = HashMap::new();
    let mut fetches: HashMap<String, (Vec<Event>, oneshot::Sender<Result<Vec<Event>>>)> =
        HashMap::new();
    let mut serial = 0u64;
    let mut heard = Instant::now();
    let mut ping = tokio::time::interval(PING);
    loop {
        let msg = tokio::select! {
            command = commands.0.recv() => {
                let out = match command {
                    None => return "closed",
                    Some(Command::Publish(event, reply)) => {
                        let msg = json!(["EVENT", event]);
                        sent.retain(|_, waiting| !waiting.is_closed());
                        sent.insert(event.id.to_hex(), reply);
                        msg
                    }
                    Some(Command::Fetch(filter, reply)) => {
                        serial += 1;
                        fetches.retain(|_, (_, waiting)| !waiting.is_closed());
                        fetches.insert(format!("q{serial}"), (vec![], reply));
                        json!(["REQ", format!("q{serial}"), filter])
                    }
                    Some(Command::Watch(id, Some(filter))) => json!(["REQ", id, filter]),
                    Some(Command::Watch(id, None)) => json!(["CLOSE", id]),
                };
                if send(&mut ws, out).await.is_err() {
                    return LOST;
                }
                continue;
            }
            _ = ping.tick() => {
                if heard.elapsed() > 3 * PING || ws.send(Message::Ping(Default::default())).await.is_err() {
                    return LOST;
                }
                continue;
            }
            msg = receive(&mut ws) => match msg {
                Ok(msg) => msg,
                Err(reason) => return reason,
            },
        };
        heard = Instant::now();
        let id = msg[1].as_str().unwrap_or_default();
        match msg[0].as_str() {
            Some("EVENT") => {
                let Some(event) = verified(&msg) else {
                    continue;
                };
                if let Some((events, _)) = fetches.get_mut(id) {
                    if events.len() < 1000 {
                        events.push(event);
                    }
                } else if !id.starts_with('q') && live.try_send(event).is_err() {
                    // Never wait here: the reader may itself be waiting for a fetch.
                    return "too many messages at once";
                }
            }
            Some("EOSE") => {
                if let Some((events, reply)) = fetches.remove(id) {
                    let _ = reply.send(Ok(events));
                    if send(&mut ws, json!(["CLOSE", id])).await.is_err() {
                        return LOST;
                    }
                }
            }
            Some("OK") => {
                if let Some(reply) = sent.remove(id) {
                    let _ = reply.send(if msg[2] == true {
                        Sent::Accepted
                    } else {
                        Sent::Rejected
                    });
                }
            }
            Some("CLOSED") => {
                if let Some((_, reply)) = fetches.remove(id) {
                    let _ = reply.send(Err("relay refused the request"));
                } else if msg[2].as_str().is_some_and(|reason| !reason.is_empty())
                    && !id.starts_with('q')
                {
                    // Not an answer to our own CLOSE: a live subscription is gone, so start over.
                    return "relay ended a subscription";
                }
            }
            _ => {}
        }
    }
}
