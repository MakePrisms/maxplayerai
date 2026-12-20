//! One foreground seller, one pinned community and one operator-selected stream.
//! No buyer, wallet, files, history fetches, or implicit opt-in from marketplace settings.
use super::{Question, Stream, identity};
use crate::{
    hook,
    seller_node::signer::{self, SignerHandle},
};
use futures_util::{SinkExt, StreamExt};
use nostr_sdk::prelude::{Event, EventId, PublicKey, Timestamp};
use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, VecDeque},
    io::Write,
    path::PathBuf,
    sync::Arc,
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
#[cfg(unix)]
const SESSION_ENDED: &str =
    "This session ended or could not deliver a text answer. Start a new thread to try again.";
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
    receive_retired(ws, retired, false).await
}

async fn receive_retired<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    retired: u64,
    profile_closed: bool,
) -> Result<Value> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => {
                let msg: Value =
                    serde_json::from_str(&text).map_err(|_| "invalid relay message")?;
                match msg[0].as_str() {
                    Some("CLOSED") if profile_closed && msg == json!(["CLOSED", "profile", ""]) => {
                        continue;
                    }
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
struct ThreadMemory {
    idle: Duration,
    parked: VecDeque<Conversation>,
}
#[derive(Clone)]
struct Conversation {
    root: EventId,
    author: PublicKey,
    job: String,
    updated: Instant,
    turn: u32,
    history: hook::History,
}

impl ThreadMemory {
    fn new(idle: Duration) -> Self {
        Self {
            idle,
            parked: VecDeque::new(),
        }
    }
    fn prune(&mut self, now: Instant) {
        self.parked
            .retain(|s| now.duration_since(s.updated) < self.idle);
    }

    // A speculative turn never extends the idle timer. Only an accepted
    // native reply can replace a parked session. One worker per listener.
    fn next(&mut self, q: &Question, author: PublicKey, now: Instant) -> Conversation {
        self.prune(now);
        self.parked
            .iter()
            .find(|s| s.root == q.root && s.author == author)
            .cloned()
            .unwrap_or_else(|| Conversation {
                root: q.root,
                author,
                job: q.source.to_hex(),
                updated: now,
                turn: 1,
                history: hook::History::default(),
            })
    }
    fn confirmed(
        &mut self,
        mut current: Conversation,
        prompt: String,
        answer: String,
        at: Instant,
    ) {
        self.prune(at);
        self.parked.retain(|s| s.job != current.job);
        current.history.turns.push(hook::HistoryTurn {
            turn: current.turn,
            prompt,
            status: "done".into(),
            answer,
        });
        let omitted = current.history.omitted;
        current.history = hook::History::trimmed(current.history.turns);
        current.history.omitted += omitted;
        current.turn += 1;
        current.updated = at;
        // Above the normal six-hour home budget of 300 starts. This cap also
        // bounds memory for operators configuring a longer idle interval.
        if self.parked.len() >= 512 {
            self.parked.pop_front();
        }
        self.parked.push_back(current);
    }
}

struct Session<S> {
    ws: WebSocketStream<S>,
    signer: SignerHandle,
    authority: PublicKey,
    since: u64,
    stream: Option<Stream>,
    pending: VecDeque<(Question, Event)>,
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
        if self.pending.iter().any(|(q, _)| q.source() == e.id) {
            return;
        }
        // Reject unscreenable tag shapes and oversized signed events before
        // they can occupy a pending slot or consume the shared hourly budget.
        if let Some(q) = stream.question(&e)
            && !q.prompt().starts_with("enable screening ")
            && crate::review::team::message_repo(&e).is_ok()
        {
            self.pending.push_back((q, e));
        }
    }

    // Fresh, non-overlapping queries. Never infer access from a message, an
    // unsigned notice, a positive subscription ACK, or a previous connection.
    async fn access(&mut self) -> Result<BTreeSet<Uuid>> {
        timeout(WAIT, self.snapshot()).await.map_err(|_| DENIED)?
    }
    async fn snapshot(&mut self) -> Result<BTreeSet<Uuid>> {
        self.roster().await.map(|(streams, _)| streams)
    }
    async fn roster(&mut self) -> Result<(BTreeSet<Uuid>, Event)> {
        self.serial += 1;
        let roster = format!("r{}", self.serial);
        let channels = format!("c{}", self.serial);
        let signer = self.authority.to_hex();
        let me = self.signer.public_key_hex().to_owned();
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
        let (mut r_done, mut c_done, mut member) = (false, false, None);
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
                        if e.kind.as_u16() != 13534 || member.is_some() || !has(&e, "member", &me) {
                            return Err(DENIED);
                        }
                        member = Some(e);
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
        if member.is_none()
            || self
                .stream
                .as_ref()
                .is_some_and(|s| !allowed.contains(&s.channel))
        {
            return Err(DENIED);
        }
        Ok((allowed, member.ok_or(DENIED)?))
    }
    #[cfg(unix)]
    async fn activation(
        &mut self,
        slug: &str,
        handle: &str,
        joined: u64,
    ) -> Result<(Uuid, EventId)> {
        let agent = PublicKey::from_hex(self.signer.public_key_hex()).map_err(|_| DENIED)?;
        let since = joined.max(now().saturating_sub(600));
        let (allowed, roster) = timeout(WAIT, self.roster()).await.map_err(|_| DENIED)??;
        let admins: BTreeSet<_> = roster
            .tags
            .iter()
            .filter_map(|tag| {
                let fields = tag.as_slice();
                if !matches!(fields.get(2).map(String::as_str), Some("admin" | "owner")) {
                    return None;
                }
                let key = PublicKey::from_hex(fields.get(1)?).ok()?;
                (fields[0] == "member" && manages(&roster, key)).then_some(key)
            })
            .collect();
        if allowed.is_empty() || admins.is_empty() {
            return Err(DENIED);
        }
        send(
            &mut self.ws,
            json!(["REQ","activate",{"kinds":[9],"authors":admins,
            "#p":[agent],"#h":allowed,"since":since,"limit":20}]),
        )
        .await?;
        // No hook, external review or conversation memory until an admin opts in.
        loop {
            let msg = receive_after_close(&mut self.ws, self.serial).await?;
            if msg[0] != "EVENT" || msg[1] != "activate" {
                continue;
            }
            let Ok(e) = serde_json::from_value::<Event>(msg[2].clone()) else {
                continue;
            };
            if let Some(channel) =
                activation_channel(&e, agent, &roster, &allowed, slug, handle, since)
            {
                let (streams, fresh) = timeout(WAIT, self.roster()).await.map_err(|_| DENIED)??;
                send(&mut self.ws, json!(["CLOSE", "activate"])).await?;
                if streams.contains(&channel) && manages(&fresh, e.pubkey) {
                    return Ok((channel, e.id));
                }
                return Err(DENIED);
            }
        }
    }
    // Create only on a vacant profile. Do not merge, replay, or sign arbitrary
    // relay metadata. Verify the signed event again after the relay ACK.
    #[cfg(unix)]
    async fn publish_profile(&mut self, handle: &str) -> Result<()> {
        self.access().await?;
        timeout(WAIT, self.ensure_profile(handle))
            .await
            .map_err(|_| "profile status uncertain; check the relay before retrying")?
    }

    #[cfg(unix)]
    async fn ensure_profile(&mut self, handle: &str) -> Result<()> {
        let author = self.signer.public_key_hex().to_owned();
        let mut published = None;
        for sub in ["profile", "verify"] {
            send(
                &mut self.ws,
                json!(["REQ",sub,{"kinds":[0],"authors":[author],"limit":1}]),
            )
            .await?;
            let mut found = false;
            loop {
                let msg = receive_retired(&mut self.ws, self.serial, published.is_some()).await?;
                if msg[1] != sub {
                    return Err(DENIED);
                }
                if msg[0] == "EOSE" {
                    break;
                }
                if msg[0] != "EVENT" || found {
                    return Err(DENIED);
                }
                let e: Event = serde_json::from_value(msg[2].clone()).map_err(|_| DENIED)?;
                if e.kind != nostr_sdk::Kind::Metadata
                    || e.pubkey.to_hex() != author
                    || e.verify().is_err()
                    || published.is_some_and(|id| id != e.id)
                {
                    return Err(DENIED);
                }
                let data: Value = serde_json::from_str(&e.content).map_err(|_| DENIED)?;
                if data["name"] != handle || data["is_agent"] != true {
                    return Err("existing Buzz profile differs; not overwriting");
                }
                found = true;
            }
            if found {
                return Ok(());
            }
            if published.is_some() {
                return Err("profile not visible after publish");
            }
            send(&mut self.ws, json!(["CLOSE", sub])).await?;
            let e = identity::profile(&self.signer, handle).await?;
            published = Some(e.id);
            send(&mut self.ws, json!(["EVENT", e])).await?;
            let ack = receive_retired(&mut self.ws, self.serial, true).await?;
            if ack[0] != "OK" || ack[1] != e.id.to_hex() || ack[2] != true {
                return Err("profile publication not confirmed");
            }
        }
        Err(DENIED)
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
    async fn listen(
        &mut self,
        serve: Seller,
        out: &mut dyn Write,
        gate: &impl Screening,
    ) -> Result<()> {
        #[cfg(unix)]
        if matches!(&serve.execution, Execution::Market(_)) && gate.market_home().is_none() {
            return Err("market: requires the running seller daemon");
        }
        self.access().await?;
        let channel = self.stream.as_ref().ok_or(DENIED)?.channel;
        send(&mut self.ws,json!(["REQ","mentions",{"kinds":[9],"#h":[channel.to_string()],"#p":[self.signer.public_key_hex()],"since":self.since}])).await?;
        self.expect(None).await?;
        let mut memory = (serve.thread_memory && matches!(serve.execution, Execution::Hook(_)))
            .then(|| ThreadMemory::new(serve.idle));
        if let Some(m) = &memory {
            let _ = writeln!(
                out,
                "Thread sessions on: {} seconds idle per author and thread.",
                m.idle.as_secs()
            );
        }
        let _ = writeln!(
            out,
            "READY: listening for explicit mentions in one stream. Ctrl+C to stop."
        );
        loop {
            if let Some(m) = &mut memory {
                m.prune(Instant::now());
            }
            let Some((q, event)) = self.pending.pop_front() else {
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
            let author = event.pubkey;
            if event.created_at.as_secs() + 120 < now() {
                continue;
            }
            let id = q.source().to_hex();
            let db = serve.home.join("buzz-claims.sqlite3");
            let execution = serve.execution.clone();
            let prompt = q.prompt().to_owned();
            let context = memory.as_mut().map(|m| m.next(&q, author, Instant::now()));
            let turn = context.clone();
            let signer = self.signer.clone();
            #[cfg(unix)]
            let mut confirmed = None;
            #[cfg(unix)]
            let mut attempted = false;
            #[cfg(unix)]
            let market = match &execution {
                Execution::Market(harness) => {
                    let (home, lane) = gate.market_home().ok_or("marketplace unavailable")?;
                    let admission = lane.admit();
                    tokio::pin!(admission);
                    let permit = loop {
                        tokio::select! {
                            biased;
                            value=&mut admission=>break value,
                            frame=receive_after_close(&mut self.ws,self.serial)=>self.enqueue(&frame?),
                        }
                    };
                    let Some(permit) = permit else { return Ok(()) };
                    let thread = super::market::Thread::new(
                        db.clone(),
                        &serve.approval,
                        &self.authority.to_hex(),
                        &q,
                        &author.to_hex(),
                        harness,
                    );
                    Some((thread, home, permit))
                }
                _ => None,
            };
            #[cfg(unix)]
            if market.is_some() {
                if !has(
                    &timeout(WAIT, self.roster()).await.map_err(|_| DENIED)??.1,
                    "member",
                    &author.to_hex(),
                ) {
                    continue;
                }
            } else {
                self.access().await?;
            }
            #[cfg(not(unix))]
            self.access().await?;
            let result = {
                let work = async {
                    let permit = gate.capacity().acquire_owned().await.map_err(|_| STORAGE)?;
                    if event.created_at.as_secs() + 120 < now() {
                        return Ok(None);
                    }
                    let claim = id.clone();
                    let fresh = tokio::task::spawn_blocking(move || {
                        reserve(
                            &mut Connection::open(db).map_err(|_| STORAGE)?,
                            &claim,
                            &author.to_hex(),
                            now(),
                        )
                    })
                    .await
                    .map_err(|_| STORAGE)??;
                    if !fresh || !gate.allow(&signer, event).await {
                        return Ok(None);
                    }
                    let (answer, permit) = match execution {
                        Execution::Hook(argv) => tokio::task::spawn_blocking(move || {
                            (answer(&argv, &id, &prompt, turn.as_ref()), permit)
                        })
                        .await
                        .map_err(|_| "hook worker failed")?,
                        #[cfg(unix)]
                        Execution::Market(harness) => {
                            let (home, lane) =
                                gate.market_home().ok_or("marketplace unavailable")?;
                            // Only hold screening capacity while screening, not while waiting
                            // for a seller slot, Docker or the signed result.
                            drop(permit);
                            attempted = true;
                            let result = super::market::run(
                                home.clone(),
                                signer.public_key_hex().to_owned(),
                                harness,
                                prompt,
                                market.as_ref().ok_or(STORAGE)?.0.clone(),
                                lane.drain.clone(),
                                market.as_ref().ok_or(STORAGE)?.2.clone(),
                            )
                            .await;
                            let permit =
                                gate.capacity().acquire_owned().await.map_err(|_| STORAGE)?;
                            let result = match result {
                                Some(answer) => {
                                    confirmed = Some((answer.job, answer.accepted));
                                    Some(answer.text)
                                }
                                None => Some(SESSION_ENDED.to_owned()),
                            };
                            (result, permit)
                        }
                    };
                    let Some(text) = answer else { return Ok(None) };
                    let reply = identity::reply(&signer, channel, &q, &text).await?;
                    let passed = gate.allow(&signer, reply.clone()).await;
                    #[cfg(unix)]
                    if !passed && confirmed.take().is_some() {
                        let notice = identity::reply(&signer, channel, &q, SESSION_ENDED).await?;
                        return Ok(gate
                            .allow(&signer, notice.clone())
                            .await
                            .then(|| (SESSION_ENDED.into(), notice)));
                    }
                    drop(permit);
                    Ok::<_, &'static str>(passed.then_some((text, reply)))
                };
                tokio::pin!(work);
                loop {
                    tokio::select! {
                        biased;
                        done=&mut work=>break done?,
                        frame=receive_after_close(&mut self.ws, self.serial)=>self.enqueue(&frame?),
                    }
                }
            };
            #[cfg(unix)]
            if let Some((thread, home, _)) = &market {
                if attempted && confirmed.is_none() {
                    thread.close(home).await;
                }
                if result.is_some()
                    && !has(
                        &timeout(WAIT, self.roster()).await.map_err(|_| DENIED)??.1,
                        "member",
                        &author.to_hex(),
                    )
                {
                    thread.close(home).await;
                    continue;
                }
            }
            let Some((text, reply)) = result else {
                continue;
            };
            #[cfg(unix)]
            if market.is_none() {
                self.access().await?;
            }
            #[cfg(not(unix))]
            self.access().await?;
            send(&mut self.ws, json!(["EVENT", reply])).await?;
            self.expect(Some(reply.id.to_hex())).await?;
            #[cfg(unix)]
            if let (Some((thread, _, _)), Some((job, accepted))) = (&market, confirmed) {
                thread.confirm(&job, &accepted).ok_or(STORAGE)?;
            }
            if let (Some(m), Some(current)) = (&mut memory, context) {
                m.confirmed(current, q.prompt.clone(), text, Instant::now());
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

fn answer(
    argv: &[String],
    id: &str,
    prompt: &str,
    context: Option<&Conversation>,
) -> Option<String> {
    let dir = tempfile::tempdir().ok()?;
    let input = hook::job_event(
        id,
        1,
        LIMIT,
        context.map_or(id, |s| s.job.as_str()),
        context.map_or(1, |s| s.turn),
        context.is_some(),
        prompt,
        Some("text/plain"),
        None,
        now() + 60 + hook::PUBLISH_MARGIN_SECS,
        context.filter(|s| s.turn > 1).map(|s| &s.history),
    );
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

trait Screening {
    #[cfg(unix)]
    fn market_home(&self) -> Option<&(Arc<crate::home::MaxplayerHome>, super::market::Lane)> {
        None
    }
    fn capacity(&self) -> Arc<tokio::sync::Semaphore>;
    async fn allow(&self, signer: &SignerHandle, event: Event) -> bool;
}

#[derive(Clone)]
pub(super) struct Gate {
    #[cfg(unix)]
    pub(super) market: Option<(Arc<crate::home::MaxplayerHome>, super::market::Lane)>,
    config: Arc<crate::home::MaxplayerConfig>,
    client: nostr_sdk::Client,
    slots: Arc<tokio::sync::Semaphore>,
}

impl Gate {
    pub(super) fn new(config: crate::home::MaxplayerConfig, client: nostr_sdk::Client) -> Self {
        Self {
            #[cfg(unix)]
            market: None,
            config: Arc::new(config),
            client,
            slots: Arc::new(tokio::sync::Semaphore::new(2)),
        }
    }

    async fn foreground(home: &std::path::Path, signer: &SignerHandle) -> Result<Self> {
        const UNAVAILABLE: &str = "Buzz content screening unavailable";
        let raw = std::fs::read_to_string(home.join("config.toml")).map_err(|_| UNAVAILABLE)?;
        let config = crate::home::parse_config_toml(&raw).map_err(|_| UNAVAILABLE)?;
        if !config.review.buzz_messages {
            return Err("review the screening disclosure and set [review] buzz_messages = true");
        }
        let keys = nostr_sdk::Keys::parse(
            &crate::home::read_key_file_hex(&home.join("key")).map_err(|_| UNAVAILABLE)?,
        )
        .map_err(|_| UNAVAILABLE)?;
        if keys.public_key().to_hex() != signer.public_key_hex() {
            return Err(UNAVAILABLE);
        }
        let client = crate::relay_transport::builder()
            .signer(keys)
            .opts(nostr_sdk::prelude::ClientOptions::new().automatic_authentication(true))
            .build();
        client
            .add_relay(&config.relay_url)
            .await
            .map_err(|_| UNAVAILABLE)?;
        let mut notes = client
            .relay(&config.relay_url)
            .await
            .map_err(|_| UNAVAILABLE)?
            .notifications();
        client.connect().await;
        crate::relay_auth::wait_for_nip42_auth(&mut notes, WAIT)
            .await
            .map_err(|_| UNAVAILABLE)?;
        Ok(Self::new(config, client))
    }
}

impl Screening for Gate {
    #[cfg(unix)]
    fn market_home(&self) -> Option<&(Arc<crate::home::MaxplayerHome>, super::market::Lane)> {
        self.market.as_ref()
    }
    fn capacity(&self) -> Arc<tokio::sync::Semaphore> {
        self.slots.clone()
    }
    async fn allow(&self, signer: &SignerHandle, event: Event) -> bool {
        let passed = matches!(
            timeout(
                Duration::from_secs(45),
                crate::review::team::buzz_pass(&self.config, &self.client, signer, event)
            )
            .await,
            Ok(Ok(()))
        );
        if !passed {
            eprintln!("seller buzz: message withheld; content review did not pass");
        }
        passed
    }
}

#[derive(Clone)]
enum Execution {
    Hook(Vec<String>),
    #[cfg(unix)]
    Market(String),
}

pub struct Seller {
    pub(super) gate: Option<Gate>,
    thread_memory: bool,
    idle: Duration,
    pub(super) approval: String,
    execution: Execution,
    home: PathBuf,
    channel: String,
    handle: String,
}

impl Seller {
    pub fn with_thread_memory(mut self, enabled: bool) -> Self {
        self.thread_memory = enabled && !self.idle.is_zero();
        self
    }

    pub fn from_home(home: PathBuf, name: &str, channel: String, handle: String) -> Result<Self> {
        let raw =
            std::fs::read_to_string(home.join("config.toml")).map_err(|_| "missing config.toml")?;
        let mut config = crate::home::parse_config_toml(&raw).map_err(|_| "invalid config.toml")?;
        #[cfg(unix)]
        if let Some(harness) = name.strip_prefix("market:") {
            if !super::market::eligible(&config, harness) {
                return Err(
                    "market: requires a free, named ACP seat with network-contained Docker delivery, no raw extra credentials and no attached tools",
                );
            }
            return Ok(Self {
                gate: None,
                thread_memory: false,
                idle: Duration::ZERO,
                approval: String::new(),
                execution: Execution::Market(harness.into()),
                home,
                channel,
                handle,
            });
        }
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
            gate: None,
            thread_memory: false,
            idle: if config.sessions.enabled() {
                Duration::from_secs(config.sessions.lifetime_secs)
            } else {
                Duration::ZERO
            },
            approval: String::new(),
            execution: Execution::Hook(hook),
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
    home: &std::path::Path,
    input: Vec<u8>,
    seller: Option<Seller>,
    out: &mut dyn Write,
) -> Result<()> {
    let creds = serde_json::from_slice(&input)
        .map_err(|_| "expected seller public key and grant, never private keys")?;
    drop(input);
    let signer = signer::existing(home).map_err(|_| "expected existing seller key in --home")?;
    run_signed(slug, authority, &creds, signer, seller, out).await
}

pub(super) async fn run_signed(
    slug: &str,
    authority: &str,
    creds: &identity::Credentials,
    signer: SignerHandle,
    seller: Option<Seller>,
    out: &mut dyn Write,
) -> Result<()> {
    let agent = PublicKey::from_hex(signer.public_key_hex()).map_err(|_| "invalid seller")?;
    let mut session = connected(slug, authority, creds, signer).await?;
    if let Some(mut seller) = seller {
        seller.approval = format!("{slug}:{}", seller.approval);
        let channel = Uuid::parse_str(&seller.channel).map_err(|_| "expected stream UUID")?;
        session.stream =
            Some(Stream::new(agent, channel, &seller.handle).ok_or("invalid handle or stream")?);
        let gate = match seller.gate.take() {
            Some(gate) => gate,
            None => Gate::foreground(&seller.home, &session.signer).await?,
        };
        session.listen(seller, out, &gate).await
    } else {
        for id in session.access().await? {
            writeln!(out, "{id}").map_err(|_| "output unavailable")?;
        }
        Ok(())
    }
}

#[cfg(unix)]
fn manages(roster: &Event, author: PublicKey) -> bool {
    let key = author.to_hex();
    let mut rows = roster
        .tags
        .iter()
        .map(|tag| tag.as_slice())
        .filter(|t| t[0] == "member" && t.get(1) == Some(&key));
    matches!(
        rows.next().and_then(|t| t.get(2)).map(String::as_str),
        Some("owner" | "admin")
    ) && rows.next().is_none()
}

#[cfg(unix)]
fn activation_channel(
    e: &Event,
    agent: PublicKey,
    roster: &Event,
    allowed: &BTreeSet<Uuid>,
    slug: &str,
    handle: &str,
    since: u64,
) -> Option<Uuid> {
    let at = e.created_at.as_secs();
    if at < since
        || at < now().saturating_sub(600)
        || at > now() + 15
        || !manages(roster, e.pubkey)
        || e.tags.iter().any(|t| t.as_slice()[0] == "e")
    {
        return None;
    }
    let mut rooms = e
        .tags
        .iter()
        .map(|tag| tag.as_slice())
        .filter(|t| t[0] == "h");
    let room = rooms.next()?;
    if room.len() != 2 || rooms.next().is_some() {
        return None;
    }
    let channel = Uuid::parse_str(&room[1]).ok()?;
    let q = Stream::new(agent, channel, handle)?.question(e)?;
    (allowed.contains(&channel) && q.prompt() == format!("enable screening {slug}"))
        .then_some(channel)
}

#[cfg(unix)]
pub(super) async fn leave(
    slug: &str,
    authority: &str,
    creds: &identity::Credentials,
    signer: SignerHandle,
) -> Result<()> {
    let mut session = connected(slug, authority, creds, signer).await?;
    session.access().await?;
    let event = identity::leave(&session.signer).await?;
    send(&mut session.ws, json!(["EVENT", event])).await?;
    session.expect(Some(event.id.to_hex())).await
}

#[cfg(unix)]
fn activation_scope(slug: &str, market: bool) -> String {
    if market {
        format!("marketplace {slug}")
    } else {
        slug.to_owned()
    }
}

#[cfg(unix)]
pub(super) async fn activate(
    slug: &str,
    authority: &str,
    creds: &identity::Credentials,
    signer: SignerHandle,
    handle: &str,
    joined: u64,
    market: bool,
) -> Result<(Uuid, EventId)> {
    let mut session = connected(slug, authority, creds, signer).await?;
    session.publish_profile(handle).await?;
    timeout(
        Duration::from_secs(120),
        session.activation(&activation_scope(slug, market), handle, joined),
    )
    .await
    .map_err(|_| DENIED)?
}

async fn connected(
    slug: &str,
    authority: &str,
    creds: &identity::Credentials,
    signer: SignerHandle,
) -> Result<Session<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>> {
    let authority =
        PublicKey::from_hex(authority).map_err(|_| "expected relay public key in hex")?;
    let ws = identity::connect(slug, &signer, creds).await?;
    Ok(Session {
        signer,
        ws,
        authority,
        since: now(),
        stream: None,
        pending: VecDeque::new(),
        serial: 0,
    })
}

#[cfg(unix)]
pub(super) async fn profile(
    slug: &str,
    authority: &str,
    creds: &identity::Credentials,
    signer: SignerHandle,
    handle: &str,
) -> Result<()> {
    if !super::valid_handle(handle) {
        return Err("invalid Buzz handle");
    }
    connected(slug, authority, creds, signer)
        .await?
        .publish_profile(handle)
        .await
}

#[cfg(test)]
mod tests;
