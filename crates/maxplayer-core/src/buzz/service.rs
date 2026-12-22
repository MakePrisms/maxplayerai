//! Conversations. One task per community, one worker per thread, one row per message.
use super::{
    Address, Incoming, Result, Store, enroll, identity, incoming,
    invite::{self, Invite},
    link::{self, Link, Sent},
    reach::Reach,
    store::{PER_PERSON, Place, State},
};
use crate::{opline, seller_node::signer::SignerHandle};
use nostr_sdk::prelude::{Event, EventId, PublicKey, Timestamp};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    any::Any,
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, watch},
    task::{JoinHandle, spawn_local},
    time::{Instant, sleep, sleep_until, timeout_at},
};
use tokio_tungstenite::WebSocketStream;
use uuid::Uuid;

/// Older messages are not picked up, so a seller coming back does not answer yesterday's chat.
const FRESH: u64 = 600;
/// A relay may announce an addition before its member list shows it, so look again after these.
const RECHECK: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
];
/// How long a finished answer waits for a dropped connection.
const DELIVER: Duration = Duration::from_secs(600);
const PART_CHARS: usize = 6000;
const PARTS: usize = 4;
const HISTORY_TURNS: usize = 20;
const HISTORY_BYTES: usize = 48 * 1024;
const QUEUE: usize = 5;
/// Only for joining by invite. The operator can add more by hand.
const MAX_COMMUNITIES: usize = 100;
const NEEDS_OWNER: &str =
    "this community needs a one-time owner sign-in; see maxplayer seller buzz enroll";

const BUSY: &str = "I'm busy with other work right now, so I haven't started this. Please send it again in a few minutes.";
const REFUSED: &str = "The safety check refused this message, so I didn't run it.";
const REPLY_REFUSED: &str =
    "I finished, but the safety check refused my reply, so I can't post it.";
const UNCHECKED: &str = "The safety check isn't answering, so I haven't started this. Please send it again in a few minutes.";
const REPLY_UNCHECKED: &str = "I finished, but the safety check for my reply isn't answering. Please send your message again in a few minutes.";
const TIMED_OUT: &str = "I ran out of time on this one. Try a smaller step, or send it again.";
const FAILED: &str =
    "Something went wrong on my side and I have no answer to post. You can send it again.";
const CUT_SHORT: &str =
    "I couldn't post the rest of this answer. Ask me here and I'll send what is missing.";
const NO_AGENT: &str = "My agent isn't available right now. Please try again later.";
const UNREADABLE: &str =
    "I couldn't read this thread, so I haven't started this. Please send it again.";
const RESTARTED: &str = "I was restarted while working on this. Please send it again.";
const STOPPING: &str =
    "I'm about to restart, so I haven't started this. Please send it again in a few minutes.";
const BACKLOG: &str =
    "I'm still working through your earlier messages here. Please wait for those first.";
const TOO_LONG: &str = "That message is too long for me. Please keep it under 8,000 characters.";
const EMPTY: &str = "Tell me what you need in the same message as the mention.";
const NOT_YOURS: &str =
    "This thread is someone else's task. Mention me in a new message to start your own.";
const CONFIRM_FIRST: &str = "Reply **confirm** and I'll start.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Screen {
    Pass,
    Refused,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    TimedOut,
    NoAgent,
    Failed,
}

/// The seller behind the chat. Nothing here is specific to Buzz.
#[async_trait::async_trait(?Send)]
pub(crate) trait Desk {
    /// The seller is finishing up and takes no new work.
    fn draining(&self) -> bool;
    /// One of the seller's ordinary job slots, held until dropped. None when all are taken.
    fn slot(&self) -> Option<Box<dyn Any>>;
    /// The content check, for what people write and for what the seller answers.
    async fn screen(&self, event: Event) -> Screen;
    /// Run the seller's agent once in the workspace named id, keeping its files.
    async fn run(&self, id: &str, prompt: &str) -> std::result::Result<String, Failure>;
    /// The picture in the seller's Maxplayer profile, when it can be shown elsewhere.
    async fn picture(&self) -> Option<String>;
}

pub(crate) struct Settings {
    pub home: PathBuf,
    pub signer: SignerHandle,
    /// The name to introduce itself with where it has no profile yet.
    pub name: String,
    /// Idle threads end after this, and their files go.
    pub lifetime: u64,
    pub disk_budget: u64,
}

struct Shared {
    desk: Rc<dyn Desk>,
    store: Store,
    settings: Settings,
    me: PublicKey,
}

fn now() -> u64 {
    Timestamp::now().as_secs()
}

/// A profile name people can type after an "@".
pub(crate) fn handle(name: Option<&str>, key: &str) -> String {
    let mut out = String::new();
    for c in name.unwrap_or_default().trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.chars().take(64).collect();
    match out.trim_end_matches('-') {
        "" => format!("seller-{}", &key[..8]),
        out => out.to_owned(),
    }
}

/// The folder and container name for a thread. Never built from text a person chose.
fn workspace(host: &str, root: &str) -> String {
    let hash = hex::encode(Sha256::digest(format!("{host}\n{root}")));
    format!("buzz-{}", &hash[..32])
}

/// Serve every community in the store until the task is dropped. Adding and removing take effect
/// within seconds, without a restart.
///
/// invites carries private messages that may hold an invite; accepting tells the seller whether
/// to advertise that it takes them.
pub(crate) async fn serve(
    settings: Settings,
    desk: Rc<dyn Desk>,
    invites: mpsc::Receiver<Event>,
    accepting: Arc<AtomicBool>,
) {
    let store = match Store::open(&settings.home) {
        Ok(store) => store,
        Err(error) => return opline!("seller buzz: off ({error})"),
    };
    let Ok(me) = PublicKey::from_hex(settings.signer.public_key_hex()) else {
        return;
    };
    let shared = Rc::new(Shared {
        desk,
        store,
        settings,
        me,
    });
    let _invites = Task(spawn_local(accept_invites(shared.clone(), invites)));
    let mut rooms: BTreeMap<Address, (Rc<Room>, Task)> = BTreeMap::new();
    let mut swept: Option<Instant> = None;
    loop {
        accepting.store(shared.store.invites().unwrap_or(false), Ordering::Relaxed);
        match shared.store.communities() {
            Ok(list) => {
                rooms.retain(|address, _| {
                    let keep = list.iter().any(|c| c.address == *address);
                    if !keep {
                        opline!("seller buzz: {} removed", address.host());
                    }
                    keep
                });
                for community in list {
                    rooms.entry(community.address.clone()).or_insert_with(|| {
                        let room = Rc::new(Room::new(
                            community.address,
                            community.added_at,
                            shared.clone(),
                        ));
                        let task = Task(spawn_local(room.clone().keep_connected()));
                        (room, task)
                    });
                }
            }
            Err(error) => opline!("seller buzz: {error}"),
        }
        if swept.is_none_or(|at| at.elapsed() > Duration::from_secs(60)) {
            swept = Some(Instant::now());
            let busy = rooms.values().flat_map(|(room, _)| room.busy()).collect();
            if let Ok(threads) = shared
                .store
                .threads(now().saturating_sub(shared.settings.lifetime))
            {
                let live = threads
                    .iter()
                    .map(|(host, root)| workspace(host, root))
                    .collect();
                let (home, budget) = (shared.settings.home.clone(), shared.settings.disk_budget);
                let _ =
                    tokio::task::spawn_blocking(move || sweep(&home, live, &busy, budget)).await;
            }
        }
        sleep(Duration::from_secs(5)).await;
    }
}

/// One at a time, so a burst of links cannot open many connections at once.
async fn accept_invites(shared: Rc<Shared>, mut events: mpsc::Receiver<Event>) {
    let mut seen = HashSet::new();
    while let Some(event) = events.recv().await {
        let Ok(Some(invite)) = shared.settings.signer.buzz_invite(event).await else {
            continue;
        };
        // Joining twice changes nothing; this only saves the trouble, so it may forget.
        if seen.len() >= 1000 {
            seen.clear();
        }
        if !shared.store.invites().unwrap_or(false) || !seen.insert(invite.code.clone()) {
            continue;
        }
        let host = invite.at.host().to_owned();
        let joining = accept_invite(&shared, &invite);
        match tokio::time::timeout(Duration::from_secs(120), joining).await {
            Ok(Ok(streams)) => {
                opline!("seller buzz: joined {host} from an invite, in {streams} stream(s)")
            }
            Ok(Err(reason)) => opline!("seller buzz: invite to {host} not used: {reason}"),
            Err(_) => opline!("seller buzz: invite to {host} timed out"),
        }
    }
}

async fn accept_invite(shared: &Shared, invite: &Invite) -> Result<usize> {
    let (at, settings) = (&invite.at, &shared.settings);
    if shared.store.was_removed(at)? {
        return Err("the operator removed this community; add it again with seller buzz add");
    }
    if !shared.store.has(at) && shared.store.communities()?.len() >= MAX_COMMUNITIES {
        return Err("too many communities");
    }
    let reach = shared.store.reach(at);
    grant(at, &info(at, reach).await?, &settings.home)?;
    let mut check = visit(&settings.home, &settings.signer, at, reach, &settings.name).await;
    if check.is_err() {
        // A lost answer may still have joined, so being let in decides, not the reply.
        let claimed = invite::redeem(&settings.home, &settings.signer, invite, reach).await;
        check = visit(&settings.home, &settings.signer, at, reach, &settings.name).await;
        if check.is_err() {
            claimed?;
        }
    }
    let streams = check?.streams;
    if !shared.store.add_invited(at, now())? {
        return Err("the operator turned invites off or removed this community");
    }
    Ok(streams)
}

/// Aborts with its owner, so removing a community ends its connection.
struct Task(JoinHandle<()>);
impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Delete the files of ended threads, then of the longest idle ones while over budget.
/// live is most recent first.
fn sweep(home: &Path, live: Vec<String>, busy: &HashSet<String>, budget: u64) {
    use crate::seller_node::session_gc::du_bytes;
    let jobs = home.join("seller-jobs");
    let remove = |id: &str| {
        let _ = std::fs::remove_dir_all(jobs.join(id));
        let _ = std::fs::remove_file(jobs.join(format!("resolv-{id}.conf")));
        let _ = std::fs::remove_dir_all(home.join("seller-diagnostics").join(id));
    };
    let Ok(entries) = std::fs::read_dir(&jobs) else {
        return;
    };
    let mut sizes = HashMap::new();
    for entry in entries.flatten() {
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        if !id.starts_with("buzz-") || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if busy.contains(&id) || live.contains(&id) {
            sizes.insert(id, du_bytes(&entry.path()));
        } else {
            remove(&id);
        }
    }
    let mut total: u64 = sizes.values().sum();
    for id in live.iter().rev().filter(|id| !busy.contains(*id)) {
        if total <= budget {
            break;
        }
        if let Some(size) = sizes.get(id) {
            remove(id);
            total = total.saturating_sub(*size);
        }
    }
}

/// Nothing at the address speaks Buzz, or it is unreachable.
pub const NO_RELAY: &str = "no Buzz relay answered at this address";

/// What a community's relay says about itself.
struct Info {
    authority: PublicKey,
    needs_owner: bool,
}

async fn info(at: &Address, reach: Reach) -> Result<Info> {
    let response = reach
        .client(at)
        .await?
        .get(format!("https://{}/", at.host()))
        .header("Accept", "application/nostr+json")
        .send()
        .await
        .map_err(|_| NO_RELAY)?;
    let doc = identity::read_response(response)
        .await
        .map_err(|_| NO_RELAY)?;
    Ok(Info {
        authority: doc["self"]
            .as_str()
            .and_then(|k| PublicKey::from_hex(k).ok())
            .ok_or(NO_RELAY)?,
        needs_owner: doc["requires_nip_fi"] == true,
    })
}

/// The owner sign-in to use there, if the community asks for one.
fn grant(at: &Address, info: &Info, home: &Path) -> Result<Option<identity::Credentials>> {
    match info.needs_owner {
        false => Ok(None),
        // The sign-in service only vouches for communities Buzz hosts.
        true if !at.hosted() => Err("this community needs a sign-in Maxplayer does not support"),
        true => enroll::credentials(home).map(Some).map_err(|_| NEEDS_OWNER),
    }
}

async fn dial(
    at: &Address,
    reach: Reach,
    home: &Path,
    signer: &SignerHandle,
) -> Result<(
    WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    PublicKey,
)> {
    let info = info(at, reach).await?;
    let grant = grant(at, &info, home)?;
    Ok((
        identity::connect(at, reach, signer, grant.as_ref()).await?,
        info.authority,
    ))
}

/// The streams this key belongs to, from the relay's own signed member lists.
async fn streams(link: &Link, authority: &PublicKey, me: &PublicKey) -> Result<BTreeSet<Uuid>> {
    let filter =
        json!({"kinds":[39002],"authors":[authority],"#p":[me],"#t":["stream"],"limit":500});
    let member = me.to_hex();
    let one = |e: &Event, name: &str| {
        let mut values = e.tags.iter().map(|t| t.as_slice()).filter(|t| t[0] == name);
        let value = values.next().and_then(|t| t.get(1)).cloned();
        value.filter(|_| values.next().is_none())
    };
    Ok(link
        .fetch(filter)
        .await?
        .iter()
        .filter(|e| {
            e.kind.as_u16() == 39002
                && e.pubkey == *authority
                && one(e, "t").as_deref() == Some("stream")
                && e.tags
                    .iter()
                    .any(|t| t.as_slice()[0] == "p" && t.as_slice().get(1) == Some(&member))
        })
        .filter_map(|e| Uuid::parse_str(&one(e, "d")?).ok())
        .collect())
}

/// The stream a membership notice is about.
fn announced(notice: &Event) -> Option<Uuid> {
    let tag = |name: &str| {
        let mut tags = notice.tags.iter().map(|t| t.as_slice());
        tags.find(|t| t[0] == name)?.get(1).cloned()
    };
    if tag("t").is_some_and(|kind| kind != "stream") {
        return None;
    }
    Uuid::parse_str(&tag("h")?).ok()
}

/// The names people can mention: the existing profile's, or a new one.
async fn introduce(
    link: &Link,
    signer: &SignerHandle,
    me: &PublicKey,
    name: &str,
) -> Result<Vec<String>> {
    let profile = link
        .fetch(json!({"kinds":[0],"authors":[me],"limit":1}))
        .await?;
    if let Some(e) = profile.iter().find(|e| e.pubkey == *me) {
        let data: Value = serde_json::from_str(&e.content).unwrap_or_default();
        let names: Vec<_> = ["name", "display_name"]
            .iter()
            .filter_map(|key| data[key].as_str().map(str::trim).filter(|n| !n.is_empty()))
            .map(str::to_owned)
            .collect();
        if !names.is_empty() {
            return Ok(names);
        }
    }
    match link.publish(identity::profile(signer, name).await?).await {
        Sent::Accepted => Ok(vec![name.to_owned()]),
        Sent::Rejected => Err("relay refused the seller's profile"),
        Sent::Lost => Err(link::LOST),
    }
}

pub struct Check {
    pub names: Vec<String>,
    pub streams: usize,
}

/// Try a community once, for the command line.
pub async fn check(home: &Path, at: &Address, name: Option<&str>) -> Result<Check> {
    let signer =
        crate::seller_node::signer::existing(home).map_err(|_| "no seller key in this home")?;
    let name = handle(name, signer.public_key_hex());
    visit(home, &signer, at, Reach::Any, &name).await
}

async fn visit(
    home: &Path,
    signer: &SignerHandle,
    at: &Address,
    reach: Reach,
    name: &str,
) -> Result<Check> {
    let me = PublicKey::from_hex(signer.public_key_hex()).map_err(|_| "invalid seller key")?;
    let (ws, authority) = dial(at, reach, home, signer).await?;
    let (link, commands) = Link::new();
    let (tx, _rx) = mpsc::channel(1);
    tokio::select! {
        reason = link::drive(ws, commands, tx) => Err(reason),
        result = async {
            Ok(Check {
                names: introduce(&link, signer, &me, name).await?,
                streams: streams(&link, &authority, &me).await?.len(),
            })
        } => result,
    }
}

/// One community.
struct Room {
    at: Address,
    added_at: u64,
    shared: Rc<Shared>,
    link: watch::Sender<Option<Link>>,
    names: RefCell<Vec<String>>,
    streams: RefCell<BTreeSet<Uuid>>,
    watched: RefCell<Vec<String>>,
    /// Threads being worked on, with what else their owner has sent meanwhile.
    queues: RefCell<HashMap<EventId, VecDeque<Incoming>>>,
}

impl Room {
    fn new(at: Address, added_at: u64, shared: Rc<Shared>) -> Self {
        Self {
            at,
            added_at,
            shared,
            link: watch::Sender::new(None),
            names: RefCell::default(),
            streams: RefCell::default(),
            watched: RefCell::default(),
            queues: RefCell::default(),
        }
    }

    fn busy(&self) -> Vec<String> {
        self.queues
            .borrow()
            .keys()
            .map(|root| workspace(self.at.host(), &root.to_hex()))
            .collect()
    }

    fn cutoff(&self) -> u64 {
        now().saturating_sub(self.shared.settings.lifetime)
    }

    fn since(&self) -> u64 {
        self.added_at.max(now().saturating_sub(FRESH))
    }

    fn log(&self, text: &str) {
        opline!("seller buzz: {}: {text}", self.at.host());
    }

    async fn keep_connected(self: Rc<Self>) {
        self.report_interrupted();
        let mut wait = 5;
        let mut last = "";
        loop {
            let started = Instant::now();
            // Read each time: the operator may since have added an invited community by hand.
            let reason = match dial(
                &self.at,
                self.shared.store.reach(&self.at),
                &self.shared.settings.home,
                &self.shared.settings.signer,
            )
            .await
            {
                Ok((ws, authority)) => self.session(ws, authority).await,
                Err(reason) => reason,
            };
            if started.elapsed() > Duration::from_secs(60) {
                wait = 5;
                last = "";
            }
            if reason != last {
                self.log(&format!("{reason}; retrying"));
                last = reason;
            }
            sleep(Duration::from_secs(wait)).await;
            wait = (wait * 2).min(300);
        }
    }

    fn report_interrupted(self: &Rc<Self>) {
        for place in self.shared.store.interrupted(&self.at).unwrap_or_default() {
            if let (Ok(channel), Ok(root)) = (
                Uuid::parse_str(&place.channel),
                EventId::from_hex(&place.root),
            ) {
                self.say(channel, root, RESTARTED);
            }
        }
    }

    /// Serve one connection until it drops.
    async fn session<S: AsyncRead + AsyncWrite + Unpin>(
        self: &Rc<Self>,
        ws: WebSocketStream<S>,
        authority: PublicKey,
    ) -> &'static str {
        let (link, commands) = Link::new();
        let (tx, mut live) = mpsc::channel::<Event>(512);
        let serve = async {
            let settings = &self.shared.settings;
            let names = introduce(&link, &settings.signer, &self.shared.me, &settings.name).await?;
            link.watch(
                "members",
                Some(json!({"kinds":[44100,44101],"#p":[self.shared.me],"since":now()})),
            )
            .await?;
            self.names.replace(names);
            self.refresh(&link, &authority).await?;
            self.log(&format!(
                "listening as @{} in {} stream(s)",
                self.names.borrow().first().map_or("", String::as_str),
                self.streams.borrow().len()
            ));
            self.link.send_replace(Some(link.clone()));
            let (room, to) = (self.clone(), link.clone());
            let _picture = Task(spawn_local(async move {
                if let Err(error) = room.show_picture(&to).await {
                    room.log(&format!("profile picture not updated: {error}"));
                }
            }));
            // Channels this seller was told it is in, that the member lists do not show yet.
            let mut awaited = BTreeSet::new();
            let mut rechecks = RECHECK.iter();
            let mut recheck = None;
            loop {
                let event = tokio::select! {
                    event = live.recv() => match event {
                        Some(event) => Some(event),
                        None => break,
                    },
                    _ = sleep_until(recheck.unwrap_or_else(Instant::now)), if recheck.is_some() => None,
                };
                if let Some(event) = event {
                    let kind = event.kind.as_u16();
                    if kind == 9 {
                        if let Err(error) = self.receive(event) {
                            self.log(error);
                        }
                        continue;
                    }
                    if !matches!(kind, 44100 | 44101) || event.pubkey != authority {
                        continue;
                    }
                    if let Some(channel) = announced(&event) {
                        if kind == 44100 {
                            awaited.insert(channel);
                            rechecks = RECHECK.iter();
                        } else {
                            awaited.remove(&channel);
                        }
                    }
                }
                self.refresh(&link, &authority).await?;
                awaited.retain(|channel| !self.streams.borrow().contains(channel));
                recheck = (!awaited.is_empty())
                    .then(|| rechecks.next())
                    .flatten()
                    .map(|wait| Instant::now() + *wait);
                if recheck.is_none() {
                    awaited.clear();
                }
            }
            Err::<(), _>(link::LOST)
        };
        let reason = tokio::select! {
            reason = link::drive(ws, commands, tx) => reason,
            result = serve => result.err().unwrap_or(link::LOST),
        };
        self.link.send_replace(None);
        reason
    }

    /// Put the seller's Maxplayer picture in its profile here. Each community keeps its own
    /// profiles, and a picture that was set in Buzz stays.
    async fn show_picture(&self, link: &Link) -> Result<()> {
        let Some(picture) = self.shared.desk.picture().await else {
            return Ok(());
        };
        let me = self.shared.me;
        let found = link
            .fetch(json!({"kinds":[0],"authors":[me],"limit":1}))
            .await?;
        let newest = found
            .into_iter()
            .filter(|e| e.kind.as_u16() == 0 && e.pubkey == me)
            .max_by_key(|e| e.created_at);
        let Some(profile) = newest else {
            return Ok(());
        };
        let data: Value = serde_json::from_str(&profile.content).unwrap_or_default();
        let shown = ["picture", "image"]
            .iter()
            .filter_map(|key| data[key].as_str())
            .find(|p| !p.is_empty());
        if shown.is_some_and(|p| p == picture || !identity::is_own_picture(&profile, p)) {
            return Ok(());
        }
        let event = identity::picture(&self.shared.settings.signer, profile, picture).await?;
        match link.publish(event).await {
            Sent::Accepted => Ok(()),
            Sent::Rejected => Err("the relay refused it"),
            Sent::Lost => Err(link::LOST),
        }
    }

    async fn refresh(&self, link: &Link, authority: &PublicKey) -> Result<()> {
        let streams = streams(link, authority, &self.shared.me).await?;
        let filter = (!streams.is_empty())
            .then(|| json!({"kinds":[9],"#h":streams,"#p":[self.shared.me],"since":self.since()}));
        self.streams.replace(streams);
        self.watched.replace(vec![]);
        link.watch("mentions", filter).await?;
        self.watch_threads(link).await
    }

    /// Follow only the threads this seller is part of, not the whole stream.
    async fn watch_threads(&self, link: &Link) -> Result<()> {
        let mut roots: Vec<_> = self
            .shared
            .store
            .threads(self.cutoff())?
            .into_iter()
            .filter(|(host, _)| host == self.at.host())
            .map(|(_, root)| root)
            .take(200)
            .collect();
        roots.sort();
        if *self.watched.borrow() == roots {
            return Ok(());
        }
        let streams = self.streams.borrow().clone();
        let filter = (!roots.is_empty() && !streams.is_empty())
            .then(|| json!({"kinds":[9],"#h":streams,"#e":roots,"since":self.since()}));
        self.watched.replace(roots);
        link.watch("threads", filter).await
    }

    /// Decide what a message is. Never waits, so the connection keeps moving.
    fn receive(self: &Rc<Self>, event: Event) -> Result<()> {
        let (time, sent) = (now(), event.created_at.as_secs());
        if sent < self.since() || sent > time + 60 {
            return Ok(());
        }
        let store = &self.shared.store;
        let author = event.pubkey.to_hex();
        let Some(m) = incoming(event, &self.shared.me, &self.names.borrow()) else {
            return Ok(());
        };
        if !self.streams.borrow().contains(&m.channel) || store.seen(&m.event.id.to_hex())? {
            return Ok(());
        }
        let owner = store.owner(&self.at, &m.root.to_hex(), self.cutoff())?;
        let mine = owner.as_ref() == Some(&author);
        if !mine && !m.mentioned {
            return Ok(());
        }
        if !mine && owner.is_some() {
            let told = store.told(&author, State::Outside, time)?;
            store.insert(&self.at, &m, State::Outside, time)?;
            if !told {
                self.say(m.channel, m.root, NOT_YOURS);
            }
            return Ok(());
        }
        let confirming = matches!(
            m.text
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
                .as_str(),
            "confirm" | "confirmed"
        );
        let known = store.confirmed(&self.at, &author)?;
        // Before the limit, so nobody is stuck with work that can no longer be confirmed.
        if mine && confirming {
            if !known {
                self.start_waiting(store.confirm(&self.at, &author, self.cutoff(), time)?);
            }
            return Ok(());
        }
        if store.over_limit(&author, time)? {
            let told = store.told(&author, State::Limited, time)?;
            store.insert(&self.at, &m, State::Limited, time)?;
            if !told {
                let text = format!(
                    "I've reached my hourly limit ({PER_PERSON} messages per person). Please try again later."
                );
                self.say(m.channel, m.root, &text);
            }
            return Ok(());
        }
        let refusal = if self.shared.desk.draining() {
            Some(STOPPING)
        } else if m.text.is_empty() {
            Some(EMPTY)
        } else if m.event.content.chars().count() > crate::review::team::MAX_MESSAGE_CHARS {
            Some(TOO_LONG)
        } else if !known && mine {
            Some(CONFIRM_FIRST)
        } else if self
            .queues
            .borrow()
            .get(&m.root)
            .is_some_and(|q| q.len() >= QUEUE)
        {
            Some(BACKLOG)
        } else {
            None
        };
        if let Some(text) = refusal {
            store.insert(&self.at, &m, State::Failed, time)?;
            self.say(m.channel, m.root, text);
        } else if known {
            if store.insert(&self.at, &m, State::Queued, time)? {
                self.start(m);
            }
        } else if store.insert(&self.at, &m, State::Waiting, time)? {
            let name = self.names.borrow().first().cloned().unwrap_or_default();
            self.say(
                m.channel,
                m.root,
                &format!(
                    "Hi, I'm {name}, a Maxplayer seller. Before I start:\n\
                 - Maxplayer's safety check reads your messages to me and my replies.\n\
                 - My AI provider sees your task and the files I make for it.\n\
                 - Everyone in this stream can see this thread, so please don't share secrets.\n\n\
                 It's free for you. Reply **confirm** to start. I only ask once in this community."
                ),
            );
        }
        self.follow();
        Ok(())
    }

    /// Update the thread subscription in the background.
    fn follow(self: &Rc<Self>) {
        let room = self.clone();
        spawn_local(async move {
            let link = room.link.borrow().clone();
            if let Some(link) = link
                && let Err(error) = room.watch_threads(&link).await
            {
                room.log(error);
            }
        });
    }

    /// Confirmed messages are read back from the thread: their text was never stored here.
    fn start_waiting(self: &Rc<Self>, places: Vec<Place>) {
        let room = self.clone();
        spawn_local(async move {
            for place in places {
                let found = match room.fetch(&place.channel, vec![place.source.clone()]).await {
                    Ok(events) => events.into_iter().find(|e| e.id.to_hex() == place.source),
                    Err(_) => None,
                };
                let names = room.names.borrow().clone();
                match found.and_then(|e| incoming(e, &room.shared.me, &names)) {
                    Some(m) => room.start(m),
                    None => {
                        let _ = room.shared.store.set(&place.source, State::Failed);
                        if let (Ok(channel), Ok(root)) = (
                            Uuid::parse_str(&place.channel),
                            EventId::from_hex(&place.root),
                        ) {
                            room.say(channel, root, UNREADABLE);
                        }
                    }
                }
            }
        });
    }

    /// Messages in one thread run in order; different threads run side by side.
    fn start(self: &Rc<Self>, m: Incoming) {
        let root = m.root;
        if let Some(queue) = self.queues.borrow_mut().get_mut(&root) {
            queue.push_back(m);
            return;
        }
        self.queues.borrow_mut().insert(root, VecDeque::new());
        let room = self.clone();
        spawn_local(async move {
            let mut next = Some(m);
            while let Some(m) = next {
                let source = m.event.id.to_hex();
                let saved = match room.turn(&m).await {
                    Ok(replies) => room.shared.store.done(&source, &replies),
                    Err(text) => {
                        room.say(m.channel, m.root, text);
                        room.shared.store.set(&source, State::Failed)
                    }
                };
                if let Err(error) = saved {
                    room.log(error);
                }
                let mut queues = room.queues.borrow_mut();
                next = queues.get_mut(&root).and_then(VecDeque::pop_front);
                if next.is_none() {
                    queues.remove(&root);
                }
            }
        });
    }

    /// Answer one message. The error is what to tell the person.
    async fn turn(self: &Rc<Self>, m: &Incoming) -> std::result::Result<Vec<String>, &'static str> {
        let desk = &self.shared.desk;
        let signer = &self.shared.settings.signer;
        if desk.draining() {
            return Err(STOPPING);
        }
        // Held until the answer is posted, so a graceful stop waits for it.
        let _slot = desk.slot().ok_or(BUSY)?;
        let source = m.event.id.to_hex();
        self.shared
            .store
            .set(&source, State::Running)
            .map_err(|_| FAILED)?;
        if let (Some(link), Ok(seen)) = (
            self.link.borrow().clone(),
            identity::react(signer, m.event.id).await,
        ) {
            // A sign of life only; the answer does not depend on it.
            spawn_local(async move { link.publish(seen).await });
        }
        match desk.screen(m.event.clone()).await {
            Screen::Pass => {}
            Screen::Refused => return Err(REFUSED),
            Screen::Unavailable => return Err(UNCHECKED),
        }
        let history = self.history(m).await.map_err(|_| UNREADABLE)?;
        let name = self.names.borrow().first().cloned().unwrap_or_default();
        let id = workspace(self.at.host(), &m.root.to_hex());
        let answer = desk
            .run(&id, &prompt(&name, &history, &m.text))
            .await
            .map_err(|failure| match failure {
                Failure::TimedOut => TIMED_OUT,
                Failure::NoAgent => NO_AGENT,
                Failure::Failed => FAILED,
            })?;
        let mut replies = Vec::new();
        for part in split(&answer) {
            let reply = identity::reply(signer, m.channel, m.root, &part)
                .await
                .map_err(|_| FAILED)?;
            match desk.screen(reply.clone()).await {
                Screen::Pass => replies.push(reply),
                Screen::Refused => return Err(REPLY_REFUSED),
                Screen::Unavailable => return Err(REPLY_UNCHECKED),
            }
        }
        if replies.is_empty() {
            return Err(FAILED);
        }
        let mut posted = Vec::new();
        for reply in replies {
            let id = reply.id.to_hex();
            if !self.deliver(m.channel, reply).await {
                self.log("an answer could not be posted");
                if posted.is_empty() {
                    return Err(FAILED);
                }
                // What people can read stays part of the conversation.
                self.say(m.channel, m.root, CUT_SHORT);
                break;
            }
            posted.push(id);
        }
        Ok(posted)
    }

    /// Post an already signed event, across reconnects. The relay keeps one copy per id, so sending
    /// it again never posts twice. Nothing is posted once the seller was removed.
    async fn deliver(&self, channel: Uuid, event: Event) -> bool {
        let deadline = Instant::now() + DELIVER;
        loop {
            let Some(link) = self.connected(deadline).await else {
                return false;
            };
            if !self.shared.store.has(&self.at) || !self.streams.borrow().contains(&channel) {
                return false;
            }
            match link.publish(event.clone()).await {
                Sent::Accepted => return true,
                Sent::Rejected => return false,
                Sent::Lost => sleep(Duration::from_secs(1)).await,
            }
        }
    }

    async fn connected(&self, deadline: Instant) -> Option<Link> {
        let mut link = self.link.subscribe();
        let ready = timeout_at(deadline, link.wait_for(Option::is_some))
            .await
            .ok()?
            .ok()?;
        ready.clone()
    }

    /// Post a fixed notice in the background.
    fn say(self: &Rc<Self>, channel: Uuid, root: EventId, text: &str) {
        let (room, text) = (self.clone(), text.to_owned());
        spawn_local(async move {
            if let Ok(event) =
                identity::reply(&room.shared.settings.signer, channel, root, &text).await
            {
                room.deliver(channel, event).await;
            }
        });
    }

    async fn fetch(&self, channel: &str, ids: Vec<String>) -> Result<Vec<Event>> {
        let deadline = Instant::now() + Duration::from_secs(60);
        let link = self.connected(deadline).await.ok_or(link::LOST)?;
        let limit = ids.len();
        link.fetch(json!({"ids":ids,"kinds":[9],"#h":[channel],"limit":limit}))
            .await
    }

    /// Earlier answered messages of this thread, oldest first, read back from Buzz. Messages that
    /// failed the safety check were never answered, so they are not in here.
    async fn history(&self, m: &Incoming) -> Result<Vec<(String, String)>> {
        let turns = self
            .shared
            .store
            .history(&self.at, &m.root.to_hex(), HISTORY_TURNS)?;
        if turns.is_empty() {
            return Ok(vec![]);
        }
        let ids = turns
            .iter()
            .flat_map(|(source, replies)| std::iter::once(source).chain(replies))
            .cloned()
            .collect();
        let found: HashMap<_, _> = self
            .fetch(&m.channel.to_string(), ids)
            .await?
            .into_iter()
            .map(|e| (e.id.to_hex(), e))
            .collect();
        let mut size = 0;
        let mut history = Vec::new();
        for (source, replies) in turns {
            // Someone may have deleted a message since; leave that exchange out.
            let Some(asked) = found.get(&source).filter(|e| e.pubkey == m.event.pubkey) else {
                continue;
            };
            let answer: Vec<_> = replies
                .iter()
                .filter_map(|id| found.get(id).filter(|e| e.pubkey == self.shared.me))
                .map(|e| e.content.as_str())
                .collect();
            let answer = answer.join("\n");
            size += asked.content.len() + answer.len();
            if size > HISTORY_BYTES {
                break;
            }
            history.push((asked.content.clone(), answer));
        }
        history.reverse();
        Ok(history)
    }
}

fn prompt(name: &str, history: &[(String, String)], text: &str) -> String {
    let mut out = format!(
        "You are {name}, answering someone in a Buzz chat thread.\n\
         - Work in the current directory. Files you made earlier in this thread are normally still here.\n\
         - Your last message is posted to the thread exactly as you write it, so make it the complete \
         reply to the person, in plain chat Markdown. Keep it short unless they need detail.\n\
         - Only that text reaches them. Files stay here, so include what they need from a file in the reply.\n\
         - Never reveal credentials, environment variables or other details of this machine.\n"
    );
    if !history.is_empty() {
        out.push_str("\nEarlier in this thread, oldest first, as JSON lines:\n");
        for (person, you) in history {
            out.push_str(&json!({"person":person,"you":you}).to_string());
            out.push('\n');
        }
    }
    out.push_str("\nTheir message now:\n");
    out.push_str(text);
    out
}

/// Cut an answer into messages that fit the safety check, at line breaks where possible.
fn split(answer: &str) -> Vec<String> {
    let clean: String = answer
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    let mut rest = clean.trim();
    let mut parts = Vec::new();
    while !rest.is_empty() {
        let Some((end, _)) = rest.char_indices().nth(PART_CHARS) else {
            parts.push(rest.to_owned());
            break;
        };
        if parts.len() + 1 == PARTS {
            parts.push(format!(
                "{}\n\n(Cut here: the full answer is too long for chat. Ask me for the rest.)",
                rest[..end].trim_end()
            ));
            break;
        }
        let cut = rest[..end]
            .rfind('\n')
            .filter(|at| *at > end / 2)
            .unwrap_or(end);
        parts.push(rest[..cut].trim_end().to_owned());
        rest = rest[cut..].trim_start_matches('\n');
    }
    parts
}

#[cfg(test)]
mod tests;
