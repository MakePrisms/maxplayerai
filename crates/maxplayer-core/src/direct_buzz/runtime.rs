//! One foreground seller, one pinned community and one operator-selected stream.
//! No buyer, wallet, files, history fetches, or implicit opt-in from marketplace settings.
use super::{Question, Stream, identity};
use crate::hook;
use futures_util::{SinkExt, StreamExt};
use nostr_sdk::prelude::{Event, EventId, Keys, PublicKey, Timestamp};
use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, VecDeque},
    io::Write,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::timeout,
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use uuid::Uuid;

pub(super) type Result<T> = std::result::Result<T, &'static str>;
const LOST: &str = "relay disconnected; restart to reauthenticate";
const DENIED: &str = "could not confirm current community and stream membership";
const STORAGE: &str = "could not reserve message id and budget";
const LIMIT: usize = 4076;
const WAIT: Duration = Duration::from_secs(15);
fn now() -> u64 {
    Timestamp::now().as_secs()
}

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
    receive_after_close(ws, 0).await
}

// Hosted Buzz acknowledges client CLOSE with ["CLOSED", id, ""]. Snapshot
// IDs are monotone and never reused. A delayed ACK may arrive during the next
// snapshot, while waiting for a publish, or while serving live mentions.
fn snapshot_ack(msg: &Value, retired: u64) -> bool {
    if msg.as_array().map(Vec::len) != Some(3) || msg[2] != "" {
        return false;
    }
    let Some(id) = msg[1].as_str() else {
        return false;
    };
    let Some(number) = id.strip_prefix('r').or_else(|| id.strip_prefix('c')) else {
        return false;
    };
    !number.starts_with('0')
        && number.bytes().all(|b| b.is_ascii_digit())
        && number.parse::<u64>().is_ok_and(|n| n <= retired)
}

async fn receive_after_close<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    retired: u64,
) -> Result<Value> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => {
                let msg: Value =
                    serde_json::from_str(&text).map_err(|_| "invalid relay message")?;
                match msg[0].as_str() {
                    Some("CLOSED") if snapshot_ack(&msg, retired) => continue,
                    Some("CLOSED") if msg[1] == "mentions" => {
                        return Err("relay closed live mentions");
                    }
                    Some("CLOSED") => return Err("relay closed membership or other subscription"),
                    Some(_) => return Ok(msg),
                    None => return Err("invalid relay message"),
                }
            }
            Some(Ok(Message::Ping(_))) => ws.flush().await.map_err(|_| LOST)?,
            Some(Ok(Message::Pong(_))) => return Ok(json!(["PONG"])),
            _ => return Err(LOST),
        }
    }
}

fn has(e: &Event, name: &str, key: &str) -> bool {
    e.tags.iter().any(|t| {
        let a = t.as_slice();
        a[0] == name && a.get(1).is_some_and(|v| v == key)
    })
}
fn room(e: &Event) -> Result<Uuid> {
    let mut tags = e.tags.iter().map(|t| t.as_slice()).filter(|t| t[0] == "d");
    let raw = tags.next().and_then(|t| t.get(1)).ok_or(DENIED)?;
    let id = Uuid::parse_str(raw).map_err(|_| DENIED)?;
    if tags.next().is_some() || id.is_nil() || id.to_string() != *raw {
        return Err(DENIED);
    }
    Ok(id)
}

// Local to one listener: exactly one relay, agent, and stream for its lifetime.
// No disk, backfill, shared cache, or reuse across authenticated connections.
#[derive(Default)]
struct ThreadMemory(VecDeque<Exchange>);

struct Exchange {
    root: EventId,
    author: PublicKey,
    at: Instant,
    prompt: String,
    answer: String,
}

impl ThreadMemory {
    fn prune(&mut self, now: Instant) {
        self.0
            .retain(|item| now.duration_since(item.at) < Duration::from_secs(900));
    }

    fn confirmed(&mut self, q: Question, author: PublicKey, answer: String, at: Instant) {
        self.prune(at);
        let same = |e: &Exchange| e.author == author && e.root == q.root;
        if self.0.iter().filter(|e| same(e)).count() >= 3 {
            if let Some(i) = self.0.iter().position(same) {
                self.0.remove(i);
            }
        }
        if self.0.len() >= 48 {
            self.0.pop_front();
        }
        self.0.push_back(Exchange {
            root: q.root,
            author,
            at,
            prompt: q.prompt,
            answer,
        });
    }

    fn context(&mut self, root: EventId, author: PublicKey, now: Instant) -> Vec<Value> {
        self.prune(now);
        self.0
            .iter()
            .filter(|e| e.author == author && e.root == root)
            .map(|e| json!({"prompt":e.prompt,"answer":e.answer}))
            .collect()
    }
}

struct Session<S> {
    ws: WebSocketStream<S>,
    keys: Keys,
    authority: PublicKey,
    since: u64,
    stream: Option<Stream>,
    pending: VecDeque<(Question, PublicKey, u64)>,
    serial: u64,
}
impl<S: AsyncRead + AsyncWrite + Unpin> Session<S> {
    fn enqueue(&mut self, msg: &Value) {
        if msg[0] != "EVENT" || msg[1] != "mentions" || self.pending.len() >= 5 {
            return;
        }
        let Some(stream) = &self.stream else { return };
        let Ok(e) = serde_json::from_value::<Event>(msg[2].clone()) else {
            return;
        };
        let time = e.created_at.as_secs();
        if time < self.since || time > now() + 15 || time + 120 < now() {
            return;
        }
        // Only verified questions enter the queue, so a replay cannot use
        // more than one pending slot. SQLite also covers in-flight/restarted jobs.
        if self.pending.iter().any(|(q, _, _)| q.source() == e.id) {
            return;
        }
        if let Some(q) = stream.question(&e) {
            self.pending.push_back((q, e.pubkey, time));
        }
    }

    // Fresh, non-overlapping queries. Never infer access from a message, an
    // unsigned notice, a positive subscription ACK, or a previous connection.
    async fn access(&mut self) -> Result<BTreeSet<Uuid>> {
        timeout(WAIT, self.snapshot()).await.map_err(|_| DENIED)?
    }
    async fn snapshot(&mut self) -> Result<BTreeSet<Uuid>> {
        self.serial += 1;
        let roster = format!("r{}", self.serial);
        let channels = format!("c{}", self.serial);
        let signer = self.authority.to_hex();
        let me = self.keys.public_key().to_hex();
        send(
            &mut self.ws,
            json!(["REQ",roster,{"authors":[signer],"kinds":[13534],"limit":1}]),
        )
        .await?;
        let mut filter = json!({"authors":[signer],"kinds":[39002],"#t":["stream"],"limit":100});
        if let Some(stream) = &self.stream {
            filter["#d"] = json!([stream.channel.to_string()]);
        }
        send(&mut self.ws, json!(["REQ", channels, filter])).await?;
        let (mut r_done, mut c_done, mut member) = (false, false, false);
        let mut seen = BTreeSet::new();
        let mut allowed = BTreeSet::new();
        while !r_done || !c_done {
            let msg = receive_after_close(&mut self.ws, self.serial - 1).await?;
            let r = msg[1] == roster;
            if !r && msg[1] != channels {
                self.enqueue(&msg);
                continue;
            }
            match msg[0].as_str() {
                Some("EOSE") => {
                    if r {
                        r_done = true
                    } else {
                        c_done = true
                    }
                }
                Some("EVENT") => {
                    let e: Event = serde_json::from_value(msg[2].clone()).map_err(|_| DENIED)?;
                    if e.pubkey != self.authority || e.verify().is_err() {
                        return Err(DENIED);
                    }
                    if r {
                        if e.kind.as_u16() != 13534 || member || !has(&e, "member", &me) {
                            return Err(DENIED);
                        }
                        member = true;
                    } else {
                        if e.kind.as_u16() != 39002 {
                            return Err(DENIED);
                        }
                        let id = room(&e)?;
                        if !seen.insert(id) || seen.len() > 100 {
                            return Err(DENIED);
                        }
                        // Buzz kind 39002 uses t for channel type, not topics.
                        // Never treat an ambiguous group/DM as a chat stream.
                        let mut types = e.tags.iter().map(|t| t.as_slice()).filter(|t| t[0] == "t");
                        let stream = types
                            .next()
                            .and_then(|t| t.get(1))
                            .is_some_and(|v| v == "stream")
                            && types.next().is_none();
                        if stream && has(&e, "p", &me) {
                            allowed.insert(id);
                        }
                    }
                }
                _ => return Err(DENIED),
            }
        }
        for id in [roster, channels] {
            send(&mut self.ws, json!(["CLOSE", id])).await?
        }
        if !member
            || self
                .stream
                .as_ref()
                .is_some_and(|s| !allowed.contains(&s.channel))
        {
            return Err(DENIED);
        }
        Ok(allowed)
    }
    async fn expect(&mut self, reply: Option<String>) -> Result<()> {
        timeout(WAIT, async {
            loop {
                let msg = receive_after_close(&mut self.ws, self.serial).await?;
                match &reply {
                    Some(id) if msg[0] == "OK" && msg[1] == *id => {
                        return if msg[2] == true {
                            Ok(())
                        } else {
                            Err("relay rejected reply")
                        };
                    }
                    None if msg[0] == "EOSE" && msg[1] == "mentions" => return Ok(()),
                    _ => self.enqueue(&msg),
                }
            }
        })
        .await
        .map_err(|_| "no confirmation from relay; not resending")?
    }
    async fn listen(&mut self, serve: Seller, out: &mut dyn Write) -> Result<()> {
        self.access().await?;
        let stream = self.stream.as_ref().ok_or(DENIED)?;
        send(&mut self.ws,json!(["REQ","mentions",{"kinds":[9],"#h":[stream.channel.to_string()],"#p":[self.keys.public_key().to_hex()],"since":self.since}])).await?;
        self.expect(None).await?;
        let mut memory = serve.thread_memory.then(ThreadMemory::default);
        if memory.is_some() {
            let _ = writeln!(
                out,
                "Thread memory on: last 3 confirmed exchanges per author, up to 15 minutes."
            );
        }
        let _ = writeln!(
            out,
            "READY: listening for explicit mentions in one stream. Ctrl+C to stop."
        );
        loop {
            let Some((q, author, created)) = self.pending.pop_front() else {
                let msg = match timeout(
                    Duration::from_secs(30),
                    receive_after_close(&mut self.ws, self.serial),
                )
                .await
                {
                    Ok(res) => res?,
                    Err(_) => timeout(WAIT, async {
                        self.ws
                            .send(Message::Ping(Default::default()))
                            .await
                            .map_err(|_| LOST)?;
                        receive_after_close(&mut self.ws, self.serial).await
                    })
                    .await
                    .map_err(|_| LOST)??,
                };
                self.enqueue(&msg);
                continue;
            };
            if created + 120 < now() {
                continue;
            }
            let id = q.source().to_hex();
            let db = serve.home.join("buzz-claims.sqlite3");
            let argv = serve.hook.clone();
            let prompt = q.prompt().to_owned();
            self.access().await?;
            let context = memory
                .as_mut()
                .map(|m| m.context(q.root, author, Instant::now()))
                .unwrap_or_default();
            let mut task = tokio::task::spawn_blocking(move || {
                if !reserve(
                    &mut Connection::open(db).map_err(|_| STORAGE)?,
                    &id,
                    &author.to_hex(),
                    now(),
                )? {
                    return Ok(None);
                }
                Ok::<_, &'static str>(answer(&argv, &id, &prompt, context))
            });
            let result = loop {
                tokio::select! {
                    biased;
                    done=&mut task=>break done.map_err(|_|"hook worker failed")??,
                    frame=receive_after_close(&mut self.ws, self.serial)=>self.enqueue(&frame?),
                }
            };
            let Some(text) = result else { continue };
            self.access().await?;
            let reply = q.reply(&self.keys, &text).ok_or("invalid hook reply")?;
            send(&mut self.ws, json!(["EVENT", reply])).await?;
            self.expect(Some(reply.id.to_hex())).await?;
            if let Some(m) = &mut memory {
                m.confirmed(q, author, text, Instant::now());
            }
            let _ = writeln!(out, "Thread reply accepted.");
        }
    }
}

// At most once, including uncertain sends and hook failures. The same home
// shares one rolling-hour cap across all processes, streams and agents.
fn reserve(db: &mut Connection, id: &str, author: &str, time: u64) -> Result<bool> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| STORAGE)?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS claims(id TEXT PRIMARY KEY, author TEXT NOT NULL, ts INTEGER NOT NULL)").map_err(|_|STORAGE)?;
    let cutoff = time.saturating_sub(3600);
    tx.execute("DELETE FROM claims WHERE ts < ?1", [cutoff])
        .map_err(|_| STORAGE)?;
    let changes = tx
        .execute(
            "INSERT OR IGNORE INTO claims SELECT ?1,?2,?3 WHERE
        (SELECT count(*) FROM claims)<50 AND (SELECT count(*) FROM claims WHERE author=?2)<10",
            params![id, author, time],
        )
        .map_err(|_| STORAGE)?;
    tx.commit().map_err(|_| STORAGE)?;
    Ok(changes == 1)
}

fn answer(argv: &[String], id: &str, prompt: &str, context: Vec<Value>) -> Option<String> {
    let dir = tempfile::tempdir().ok()?;
    let input = hook::job_event(
        id,
        1,
        LIMIT,
        id,
        1,
        false,
        prompt,
        Some("text/plain"),
        None,
        now() + 60 + hook::PUBLISH_MARGIN_SECS,
        None,
    );
    // Not a marketplace session: keep job_id, prompt and v1 history semantics
    // intact. Only a context-aware hook needs to understand this optional field.
    let input = if context.is_empty() {
        input
    } else {
        let mut event: Value = serde_json::from_slice(&input).ok()?;
        event["buzz_context"] = Value::Array(context);
        let mut bytes = serde_json::to_vec(&event).ok()?;
        bytes.push(b'\n');
        bytes
    };
    let report = hook::run_with_env(
        argv,
        &input,
        dir.path(),
        Instant::now() + Duration::from_secs(60),
        std::env::vars_os().filter(|(k, _)| k == "PATH" || k == "LANG"),
    );
    match hook::classify_job(&report, LIMIT) {
        hook::JobOutcome::Answer(a) if a.status == hook::HookStatus::Done => Some(a.answer),
        _ => None,
    }
}

pub struct Seller {
    thread_memory: bool,
    hook: Vec<String>,
    home: PathBuf,
    channel: String,
    handle: String,
}

impl Seller {
    pub fn with_thread_memory(mut self, enabled: bool) -> Self {
        self.thread_memory = enabled;
        self
    }

    pub fn from_home(home: PathBuf, name: &str, channel: String, handle: String) -> Result<Self> {
        let raw =
            std::fs::read_to_string(home.join("config.toml")).map_err(|_| "missing config.toml")?;
        let mut config = crate::home::parse_config_toml(&raw).map_err(|_| "invalid config.toml")?;
        let hook = config
            .agents
            .remove(name)
            .and_then(|p| p.hook)
            .filter(|args| {
                args.first()
                    .is_some_and(|p| std::path::Path::new(p).is_absolute())
            })
            .ok_or("expected an explicitly configured hook with absolute executable path")?;
        Ok(Self {
            thread_memory: false,
            hook,
            home,
            channel,
            handle,
        })
    }
}

/// Without a seller, list signed joined stream identifiers only. Never select
/// a stream by order, register a profile, join a new community, or fetch history.
pub async fn run(
    slug: &str,
    authority: &str,
    input: Vec<u8>,
    seller: Option<Seller>,
    out: &mut dyn Write,
) -> Result<()> {
    let host = identity::host(slug)?;
    let authority =
        PublicKey::from_hex(authority).map_err(|_| "expected relay public key in hex")?;
    let (keys, ws) = identity::connect(&host, input).await?;
    let mut session = Session {
        keys,
        ws,
        authority,
        since: now(),
        stream: None,
        pending: VecDeque::new(),
        serial: 0,
    };
    if let Some(seller) = seller {
        let channel = Uuid::parse_str(&seller.channel).map_err(|_| "expected stream UUID")?;
        session.stream = Some(
            Stream::new(session.keys.public_key(), channel, &seller.handle)
                .ok_or("invalid handle or stream")?,
        );
        session.listen(seller, out).await
    } else {
        for id in session.access().await? {
            writeln!(out, "{id}").map_err(|_| "output unavailable")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
