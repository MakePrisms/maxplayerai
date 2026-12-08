//! `maxplayer team dms`: people DM a team from bitchat or any NIP-17 Nostr DM app.
//!
//! The team's DM address is a member's own key. `team watch` on a home where `dms allow` allowed
//! someone posts each DM from an allowed key (NIP-17 kind 14 in a NIP-59 gift wrap) to that team
//! as `<label> (via DM): <text>`, and sends the team's new delivered messages, this home's own
//! included, to every allowed key as DMs. Only plain text; nothing older than the first watch with
//! an allowed key is sent either way. On one home a key can DM one team.
use super::*;

/// bitchat's default relays for private messages (bitchat/Nostr/NostrRelayManager.swift).
pub const DM_RELAYS: [&str; 4] = ["wss://relay.damus.io", "wss://nos.lol", "wss://relay.primal.net", "wss://offchain.pub"];
/// bitchat shows a plain NIP-17 DM by putting its first 255 characters into a private-message
/// packet whose content may be at most 255 UTF-8 bytes (one length byte); a longer one is cut, and
/// one whose first 255 characters are over 255 bytes is dropped (ViewModels/NostrInboundPipeline
/// `handleStandardNIP17Message`, Protocols/Packets.swift `PrivateMessagePacket`). So a message
/// goes as parts of at most this many UTF-8 bytes plus a `(i/n) ` prefix of at most 10 bytes,
/// and every part stays within 255 bytes.
pub const PART: usize = 245;
/// The most a whole part, prefix included, may take in UTF-8 bytes.
pub const PART_MAX_BYTES: usize = 255;
/// Messages one allowed key can post to the team per minute; more are dropped.
pub const RATE: u32 = 20;
/// A label is what the team sees in front of a DM: 1–40 characters.
pub const LABEL_MAX: usize = 40;
/// NIP-59 gift wraps carry a created_at up to two days in the past.
const WRAP_LOOKBACK: u64 = 3 * 86400;
const POLL: Duration = Duration::from_secs(4);
/// Longest wait for one DM relay publish.
const PUBLISH_WAIT: Duration = Duration::from_secs(10);
/// Posted rumor ids kept for dedupe across restarts (the subscription re-reads three days).
const SEEN_MAX: usize = 20_000;
/// Gift wraps already looked at in this run (one wrap arrives once per relay).
const WRAPS_SEEN_MAX: usize = 50_000;
/// Gift wraps waiting between the relay listener and the loop, and DMs waiting for the team relay;
/// more are dropped and counted in the log.
const QUEUE: usize = 1024;
/// Team messages older than this are not sent to phones; sent and relayed ids are kept twice as long.
pub const OUT_WINDOW: u64 = 86400;
/// With nobody allowed, how often the watch checks again (without connecting to the DM relays).
const IDLE_CHECK: Duration = Duration::from_secs(30);

/// `team/dms.json`: per team channel, allowed keys (hex) and their labels.
#[derive(Serialize, Deserialize, Default)]
pub struct Allowed {
    #[serde(default)]
    pub teams: BTreeMap<String, BTreeMap<String, String>>,
}

/// `team/dms-<channel>.json`: the first run's time and the DMs already posted.
#[derive(Serialize, Deserialize, Default)]
pub struct Progress {
    /// Messages (either way) created before the first run are never sent.
    pub since: u64,
    /// No DM created before this is posted: one second past the newest rumor time ever dropped
    /// from `seen`, so a forgotten id can never be posted again.
    #[serde(default)]
    pub floor: u64,
    /// Rumor ids posted to the team with their rumor times, oldest first.
    #[serde(default)]
    pub seen: Vec<(String, u64)>,
    #[serde(skip)]
    ids: BTreeSet<String>,
    /// Team messages already sent to phones, with their times.
    #[serde(default)]
    pub forwarded: BTreeMap<String, u64>,
    /// Team posts this home made from a DM: the key that sent the DM and when, so it is not sent
    /// back to them.
    #[serde(default)]
    pub relayed: BTreeMap<String, (String, u64)>,
}
impl Progress {
    pub fn posted(&self, id: &str) -> bool {
        self.ids.contains(id)
    }
    /// Record a posted rumor id and its rumor time, keeping the newest [`SEEN_MAX`].
    pub fn mark_posted(&mut self, id: String, at: u64) {
        self.ids.insert(id.clone());
        self.seen.push((id, at));
        if self.seen.len() > SEEN_MAX {
            let drop = self.seen.len() - SEEN_MAX;
            for (old, old_at) in self.seen.drain(..drop) {
                self.ids.remove(&old);
                self.floor = self.floor.max(old_at.saturating_add(1));
            }
        }
    }
    /// The oldest rumor time a DM may have: after the first run, after every forgotten id, and
    /// at most [`WRAP_LOOKBACK`] before the newest DM posted, so a restart re-reads days, not the
    /// whole history.
    /// Forget sent and relayed ids older than twice [`OUT_WINDOW`]; true when any went.
    pub fn prune(&mut self, now_secs: u64) -> bool {
        let keep = now_secs.saturating_sub(2 * OUT_WINDOW);
        let before = self.forwarded.len() + self.relayed.len();
        self.forwarded.retain(|_, at| *at >= keep);
        self.relayed.retain(|_, (_, at)| *at >= keep);
        before != self.forwarded.len() + self.relayed.len()
    }
    pub fn dm_floor(&self) -> u64 {
        let newest = self.seen.iter().map(|(_, at)| *at).max().unwrap_or(0);
        self.since.max(self.floor).max(newest.saturating_sub(WRAP_LOOKBACK))
    }
}

/// Why a DM was not posted.
#[derive(Debug, PartialEq)]
pub enum Dropped {
    NotADm,
    Forged,
    Old,
    Empty,
    NotAllowed,
    RateLimited(String),
    /// A bitchat packet (delivery or read receipt, "favorited" notice): not text for the team.
    Packet,
}

/// A label shown to the team: 1–40 characters, no controls or invisible format characters.
pub fn validate_label(label: &str) -> Result<()> {
    let n = label.chars().count();
    if n == 0 || n > LABEL_MAX || display_text(label) != label || label.trim() != label {
        return Err(format!("a label is 1–{LABEL_MAX} printable characters without leading or trailing spaces").into());
    }
    Ok(())
}

/// The team post for one DM: the label the member chose, then the text, cut to the team limit.
/// Every line after the first starts with `> `, so a DM cannot fake a line from another sender.
pub fn team_text(label: &str, text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let body = text.lines().collect::<Vec<_>>().join("\n> ");
    Some(format!("{label} (via DM): {body}").chars().take(8000).collect())
}

/// How a team message reads on a phone: the sender's own name with its key, as everywhere else.
pub fn phone_text(name: Option<&str>, from_hex: &str, text: &str) -> String {
    let who = match name {
        Some(n) => format!("{} ({})", display_text(n), short(from_hex)),
        None => short(from_hex).to_owned(),
    };
    format!("{who}: {text}")
}

/// One message as DM parts of at most [`PART`] UTF-8 bytes plus a `(i/n) ` prefix, cut between
/// characters, at a space where there is one in the second half of the part.
pub fn dm_parts(text: &str) -> Vec<String> {
    let mut parts = vec![];
    let mut rest = text;
    while rest.len() > PART {
        let mut end = PART;
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let cut = rest[..end].rfind(' ').filter(|i| *i >= PART / 2).unwrap_or(end);
        parts.push(rest[..cut].to_owned());
        rest = rest[cut..].trim_start_matches(' ');
    }
    parts.push(rest.to_owned());
    let n = parts.len();
    if n == 1 {
        return parts;
    }
    parts.into_iter().enumerate().map(|(i, p)| format!("({}/{n}) {p}", i + 1)).collect()
}

/// At most [`RATE`] posts per key per minute.
#[derive(Default)]
pub struct RateLimit {
    window: BTreeMap<String, (u64, u32)>,
}
impl RateLimit {
    pub fn admit(&mut self, key: &str, now_secs: u64) -> bool {
        let minute = now_secs / 60;
        let slot = self.window.entry(key.to_owned()).or_insert((minute, 0));
        if slot.0 != minute {
            *slot = (minute, 0);
        }
        slot.1 += 1;
        slot.1 <= RATE
    }
}

/// Open one gift wrap addressed to `keys`: the sender, rumor id and text of a NIP-17 DM (kind 14)
/// whose rumor author is the key that signed the seal, created at or after `since`, with the
/// rumor's time.
pub async fn open_dm(keys: &Keys, wrap: &Event, since: u64) -> std::result::Result<(PublicKey, EventId, u64, String), Dropped> {
    use nostr_sdk::nostr::nips::nip59::{Error as WrapError, UnwrappedGift};
    let gift = UnwrappedGift::from_gift_wrap(keys, wrap).await.map_err(|e| match e {
        WrapError::SenderMismatch => Dropped::Forged,
        _ => Dropped::NotADm,
    })?;
    let mut rumor = gift.rumor;
    if rumor.kind != Kind::PrivateDirectMessage {
        return Err(Dropped::NotADm);
    }
    // Checked by the unwrap as well; kept so the rule does not depend on the library.
    if rumor.pubkey != gift.sender {
        return Err(Dropped::Forged);
    }
    if rumor.created_at.as_secs() < since {
        return Err(Dropped::Old);
    }
    let id = rumor.id();
    Ok((gift.sender, id, rumor.created_at.as_secs(), rumor.content))
}

/// Whether one opened DM goes to the team, and as what: allowed sender, under the rate limit,
/// not empty. Nothing is recorded for a dropped DM, so a sender allowed later is not shut out.
pub fn admit_dm(
    allowed: Option<&BTreeMap<String, String>>,
    limit: &mut RateLimit,
    sender: &PublicKey,
    text: &str,
    now_secs: u64,
) -> std::result::Result<String, Dropped> {
    let label = allowed.and_then(|m| m.get(&sender.to_hex())).ok_or(Dropped::NotAllowed)?;
    if text.starts_with("bitchat1:") {
        return Err(Dropped::Packet);
    }
    let body = team_text(label, text).ok_or(Dropped::Empty)?;
    if !limit.admit(&sender.to_hex(), now_secs) {
        return Err(Dropped::RateLimited(label.clone()));
    }
    Ok(body)
}

/// The gift wraps for one message to `receiver`, one per part; part i's rumor is dated `at + i` so
/// clients that sort by time show them in order.
pub async fn dm_wraps(keys: &Keys, receiver: PublicKey, text: &str, at: u64) -> Result<Vec<Event>> {
    let mut out = vec![];
    for (i, part) in dm_parts(text).into_iter().enumerate() {
        let rumor = EventBuilder::private_msg_rumor(receiver, part)
            .custom_created_at(Timestamp::from(at + i as u64))
            .build(keys.public_key());
        out.push(EventBuilder::gift_wrap(keys, &receiver, rumor, Vec::<Tag>::new()).await?);
    }
    Ok(out)
}

fn write_private(path: &Path, value: &impl Serialize) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let _ = fs::remove_file(&tmp);
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(serde_json::to_string_pretty(value)?.as_bytes())?;
    f.sync_all()?;
    fs::rename(tmp, path)?;
    Ok(())
}
fn read_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(serde_json::from_str(&s)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

/// A DM accepted for a team but not posted yet (the team relay refused or was unreachable).
struct Pending {
    channel: String,
    id: String,
    at: u64,
    sender: String,
    label: String,
    body: String,
}

/// One stored team message, as the DM side sees it.
pub struct TeamRow {
    pub channel: String,
    pub id: String,
    pub author: String,
    pub at: u64,
    pub text: String,
    pub delivered: bool,
    /// The author's member name, when known.
    pub name: Option<String>,
}

/// One team message for phones: who gets it and as what.
#[derive(Debug, PartialEq)]
pub struct Outgoing {
    pub id: String,
    pub at: u64,
    pub to: Vec<String>,
    pub text: String,
}

/// What goes to phones for one team: each delivered message not sent before, from the first run on
/// and at most [`OUT_WINDOW`] old, to every allowed key but the one whose DM it relays. A post this
/// home made from a DM is labelled already and goes as it is; any other carries its sender's name
/// and key. One nobody gets (only its own sender is allowed) is still returned, so it is recorded.
pub fn outgoing(rows: &[&TeamRow], me: &str, allowed: &BTreeMap<String, String>, p: &Progress, now_secs: u64) -> Vec<Outgoing> {
    let from = p.since.max(now_secs.saturating_sub(OUT_WINDOW));
    rows.iter()
        .filter(|r| r.delivered && r.at >= from && !p.forwarded.contains_key(&r.id))
        .map(|r| {
            let origin = p.relayed.get(&r.id).filter(|_| r.author == me).map(|(k, _)| k.as_str());
            Outgoing {
                id: r.id.clone(),
                at: r.at,
                to: allowed.keys().filter(|k| Some(k.as_str()) != origin).cloned().collect(),
                text: match origin {
                    Some(_) => r.text.clone(),
                    None => phone_text(r.name.as_deref(), &r.author, &r.text),
                },
            }
        })
        .collect()
}

impl Home {
    fn dms_allowed(&self) -> Result<Allowed> {
        read_or_default(&self.path("dms.json"))
    }
    fn private_team(&self, team: &str) -> Result<Team> {
        let t = self.load()?.resolve(team)?.clone();
        if t.open {
            return Err("DMs work for private teams only".into());
        }
        Ok(t)
    }
    /// The joined (private) team and its allowed keys with labels.
    pub fn dms_list(&self, team: &str) -> Result<(Team, BTreeMap<String, String>)> {
        let t = self.load()?.resolve(team)?.clone();
        let allowed = self.dms_allowed()?.teams.remove(&t.channel).unwrap_or_default();
        Ok((t, allowed))
    }
    /// Allow `who` (npub or hex) to DM the team; the team sees `label` in front of its messages.
    pub fn dms_allow(&self, team: &str, who: &str, label: &str) -> Result<(Team, PublicKey)> {
        validate_label(label)?;
        let key = PublicKey::parse(who).map_err(|_| "not a public key (npub or hex)")?;
        let _lock = self.lock()?;
        let t = self.private_team(team)?;
        if key == self.keys.public_key() {
            return Err("that is this home's own key".into());
        }
        let mut a = self.dms_allowed()?;
        if let Some((other, _)) = a.teams.iter().find(|(c, keys)| **c != t.channel && keys.contains_key(&key.to_hex())) {
            let name = self.load()?.teams.get(other).map(|o| o.name.clone()).unwrap_or_else(|| other.clone());
            return Err(format!("that key may already DM {}; on one home a key can DM one team (dms deny it there first)", display_text(&name)).into());
        }
        a.teams.entry(t.channel.clone()).or_default().insert(key.to_hex(), label.to_owned());
        write_private(&self.path("dms.json"), &a)?;
        Ok((t, key))
    }
    /// Stop relaying for `who`; false when it was not allowed.
    pub fn dms_deny(&self, team: &str, who: &str) -> Result<(Team, bool)> {
        let key = PublicKey::parse(who).map_err(|_| "not a public key (npub or hex)")?;
        let _lock = self.lock()?;
        let t = self.load()?.resolve(team)?.clone();
        let mut a = self.dms_allowed()?;
        let removed = a.teams.get_mut(&t.channel).is_some_and(|m| m.remove(&key.to_hex()).is_some());
        write_private(&self.path("dms.json"), &a)?;
        Ok((t, removed))
    }
    /// `team/dms-<channel>.json`, with `since` set on the first run.
    pub fn dms_progress(&self, channel: &str) -> Result<Progress> {
        let mut p: Progress = read_or_default(&self.path(&format!("dms-{channel}.json")))?;
        p.ids = p.seen.iter().map(|(id, _)| id.clone()).collect();
        if p.since == 0 {
            p.since = now();
            self.save_dms_progress(channel, &p)?;
        }
        Ok(p)
    }
    pub fn save_dms_progress(&self, channel: &str, p: &Progress) -> Result<()> {
        write_private(&self.path(&format!("dms-{channel}.json")), p)
    }

    /// Joined private teams on this home with at least one allowed key, and those keys' labels.
    fn dms_active(&self) -> Result<Vec<(Team, BTreeMap<String, String>)>> {
        let state = self.load()?;
        let allowed = self.dms_allowed()?;
        Ok(allowed
            .teams
            .into_iter()
            .filter(|(_, keys)| !keys.is_empty())
            .filter_map(|(channel, keys)| state.teams.get(&channel).filter(|t| !t.open).map(|t| (t.clone(), keys)))
            .collect())
    }
    fn progress_for<'a>(&self, progress: &'a mut BTreeMap<String, Progress>, channel: &str) -> Result<&'a mut Progress> {
        if !progress.contains_key(channel) {
            progress.insert(channel.to_owned(), self.dms_progress(channel)?);
        }
        Ok(progress.get_mut(channel).expect("inserted above"))
    }

    /// The DM side of `team watch`: while a joined private team on this home has allowed keys,
    /// a DM to this home's key from an allowed key is posted to that team, and the team's new
    /// delivered messages go to its allowed keys as DMs, through `relays`. Returns only once
    /// `stopped`; errors are logged and retried with back-off, never ending the watch.
    pub(crate) async fn dms_serve(&self, relays: &[String], stopped: &dyn Fn() -> bool) {
        let mut failures = 0u32;
        while !stopped() {
            let wait = match self.dms_session(relays, stopped).await {
                Ok(()) => {
                    failures = 0;
                    Duration::from_secs(1)
                }
                Err(e) => {
                    failures += 1;
                    maxplayer_core::opline!("team dms: {}", display_text(&e.to_string()));
                    Duration::from_secs((2u64 << failures.min(5)).min(60))
                }
            };
            let until = tokio::time::Instant::now() + wait;
            while tokio::time::Instant::now() < until && !stopped() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }

    /// One connection to the DM relays, for as long as some team has allowed keys. With none, it
    /// waits [`IDLE_CHECK`] without connecting and returns.
    async fn dms_session(&self, relays: &[String], stopped: &dyn Fn() -> bool) -> Result<()> {
        if self.dms_active()?.is_empty() {
            let until = tokio::time::Instant::now() + IDLE_CHECK;
            while tokio::time::Instant::now() < until && !stopped() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            return Ok(());
        }
        let client = Client::builder().signer(self.keys.clone()).build();
        for r in relays {
            client.add_relay(r.as_str()).await?;
        }
        client.connect().await;
        let result = self.dms_connected(&client, relays, stopped).await;
        let _ = tokio::time::timeout(CLIENT_SHUTDOWN_WAIT, client.shutdown()).await;
        result
    }

    /// A listener task moves gift wraps from the DM relays into a queue, so a slow team relay or
    /// review never makes the relay pool drop notifications; each DM publish waits at most 10 s.
    async fn dms_connected(&self, client: &Client, relays: &[String], stopped: &dyn Fn() -> bool) -> Result<()> {
        let me = self.keys.public_key();
        let mut progress: BTreeMap<String, Progress> = BTreeMap::new();
        let mut floor = u64::MAX;
        // The subscription's floor covers these teams; when the set changes, reconnect.
        let mut teams: BTreeSet<String> = BTreeSet::new();
        for (t, _) in self.dms_active()? {
            floor = floor.min(self.progress_for(&mut progress, &t.channel)?.dm_floor());
            teams.insert(t.channel);
        }
        // NIP-17 inbox relays, so DM apps that read them know where to send.
        let inbox = EventBuilder::new(Kind::InboxRelays, "").tags(relays.iter().filter_map(|r| Tag::parse(["relay", r.as_str()]).ok()));
        match tokio::time::timeout(PUBLISH_WAIT, client.send_event_builder_to(relays.iter().map(String::as_str), inbox)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => maxplayer_core::opline!("team dms: DM relay list not published: {e}"),
            Err(_) => maxplayer_core::opline!("team dms: DM relay list not published: timed out"),
        }
        maxplayer_core::opline!("team dms: DM address {} on {} relay(s)", me.to_bech32()?, relays.len());

        let lost = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(QUEUE);
        let mut notes = client.notifications();
        let lost_in_listener = lost.clone();
        let listener = tokio::spawn(async move {
            use std::sync::atomic::Ordering::Relaxed;
            let lost = lost_in_listener;
            let mut wraps_seen: BTreeSet<EventId> = BTreeSet::new();
            loop {
                match notes.recv().await {
                    Ok(RelayPoolNotification::Event { event, .. }) if event.kind == Kind::GiftWrap => {
                        if wraps_seen.len() >= WRAPS_SEEN_MAX {
                            wraps_seen.clear();
                        }
                        if wraps_seen.insert(event.id) && tx.try_send(*event).is_err() {
                            lost.fetch_add(1, Relaxed);
                        }
                    }
                    Ok(RelayPoolNotification::Shutdown) => return,
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        lost.fetch_add(n, Relaxed);
                    }
                    Err(_) => return,
                }
            }
        });
        let filter = Filter::new().kind(Kind::GiftWrap).pubkey(me).since(Timestamp::from(floor.saturating_sub(WRAP_LOOKBACK)));
        let result = async {
            client.subscribe(filter, None).await?;
            let mut limit = RateLimit::default();
            let mut pending: Vec<Pending> = vec![];
            let mut tick = tokio::time::interval(POLL);
            // The store as last scanned: the team side is only read again once it changed.
            let mut scanned = None;
            loop {
                tokio::select! {
                    wrap = rx.recv() => {
                        let Some(wrap) = wrap else { return Err("the DM relay listener stopped".into()) };
                        let (sender, id, at, text) = match open_dm(&self.keys, &wrap, 0).await {
                            Ok(dm) => dm,
                            Err(Dropped::Forged) => {
                                maxplayer_core::opline!("team dms: dropped a DM whose seal and rumor authors differ");
                                continue;
                            }
                            Err(_) => continue,
                        };
                        let from = sender.to_hex();
                        let active = self.dms_active()?;
                        let Some((t, labels)) = active.iter().find(|(_, keys)| keys.contains_key(&from)) else {
                            maxplayer_core::opline!("team dms: dropped a DM from {} (not allowed)", short(&from));
                            continue;
                        };
                        let p = self.progress_for(&mut progress, &t.channel)?;
                        let id = id.to_hex();
                        if at < p.dm_floor() || p.posted(&id) || pending.iter().any(|q| q.id == id) {
                            continue;
                        }
                        match admit_dm(Some(labels), &mut limit, &sender, &text, now()) {
                            Ok(_) if pending.len() >= QUEUE => {
                                lost.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            Ok(body) => pending.push(Pending { channel: t.channel.clone(), id, at, sender: from.clone(), label: labels[&from].clone(), body }),
                            Err(Dropped::RateLimited(l)) => maxplayer_core::opline!("team dms: dropped a DM from {} (over {RATE} a minute)", display_text(&l)),
                            Err(_) => {}
                        }
                        self.post_pending(&mut pending, &mut progress).await?;
                    }
                    _ = tick.tick() => {
                        if stopped() {
                            return Ok(());
                        }
                        let dropped = lost.swap(0, std::sync::atomic::Ordering::Relaxed);
                        if dropped > 0 {
                            maxplayer_core::opline!("team dms: dropped {dropped} DM(s): the queue was full (the team relay is slow or down)");
                        }
                        self.post_pending(&mut pending, &mut progress).await?;
                        let active = self.dms_active()?;
                        if pending.is_empty() && active.iter().map(|(t, _)| &t.channel).ne(teams.iter()) {
                            // A team gained or lost its allowed keys; its DMs may be older than
                            // this subscription's floor, so subscribe again.
                            return Ok(());
                        }
                        let now_store = self.store_signature();
                        if now_store != scanned {
                            self.dms_forward(client, relays, &active, &mut progress).await?;
                            scanned = now_store;
                        }
                    }
                }
            }
        }
        .await;
        listener.abort();
        result
    }

    /// Send each team's new delivered messages to its allowed keys (see [`outgoing`]). A message is
    /// recorded as sent before its DMs go out: a relay that refuses one is logged, not retried.
    async fn dms_forward(
        &self,
        client: &Client,
        relays: &[String],
        active: &[(Team, BTreeMap<String, String>)],
        progress: &mut BTreeMap<String, Progress>,
    ) -> Result<()> {
        let me = self.me();
        let rows: Vec<TeamRow> = {
            let _lock = self.lock_async().await?;
            let state = self.load()?;
            self.stored()?
                .into_iter()
                .filter(|s| active.iter().any(|(t, _)| t.channel == s.channel))
                .map(|s| {
                    let author = s.event.pubkey.to_hex();
                    TeamRow {
                        delivered: self.status(&state, &s) == Status::Delivered,
                        name: state.member_name(&s.channel, &author).map(str::to_owned),
                        id: s.event.id.to_hex(),
                        at: s.event.created_at.as_secs(),
                        text: s.event.content.clone(),
                        channel: s.channel,
                        author,
                    }
                })
                .collect()
        };
        for (t, allowed) in active {
            let p = self.progress_for(progress, &t.channel)?;
            let team_rows: Vec<&TeamRow> = rows.iter().filter(|r| r.channel == t.channel).collect();
            let out = outgoing(&team_rows, &me, allowed, p, now());
            if p.prune(now()) {
                self.save_dms_progress(&t.channel, p)?;
            }
            for o in out {
                // Recorded before it goes out, so a restart never sends it twice.
                p.forwarded.insert(o.id, o.at);
                self.save_dms_progress(&t.channel, p)?;
                for key in o.to {
                    let Ok(receiver) = PublicKey::from_hex(&key) else { continue };
                    let wraps = match dm_wraps(&self.keys, receiver, &o.text, now()).await {
                        Ok(w) => w,
                        Err(e) => {
                            maxplayer_core::opline!("team dms: could not wrap a DM for {}: {e}", short(&key));
                            continue;
                        }
                    };
                    let mut accepted = vec![];
                    for w in &wraps {
                        accepted.push(publish_dm(client, relays, w).await);
                    }
                    let sent = accepted.iter().filter(|n| **n > 0).count();
                    let fewest = accepted.iter().min().copied().unwrap_or(0);
                    maxplayer_core::opline!(
                        "team dms: DM -> {} ({sent}/{} part(s) sent; each on at least {fewest} of {} relays)",
                        short(&key),
                        wraps.len(),
                        relays.len()
                    );
                }
            }
        }
        Ok(())
    }
    /// Size and change time of the message log and team state: what the team side's view of
    /// delivered messages depends on.
    fn store_signature(&self) -> Option<Vec<(u64, std::time::SystemTime)>> {
        ["messages.jsonl", "state.json"]
            .iter()
            .map(|f| fs::metadata(self.path(f)).and_then(|m| Ok((m.len(), m.modified()?))).ok())
            .collect()
    }

    /// Post queued DMs to their teams in order; stop at the first failure and keep the rest queued.
    async fn post_pending(&self, pending: &mut Vec<Pending>, progress: &mut BTreeMap<String, Progress>) -> Result<()> {
        let mut done = 0;
        for q in pending.iter() {
            match self.send(&q.channel, &q.body).await {
                Ok(event_id) => {
                    maxplayer_core::opline!("team dms: team <- {}", display_text(&q.label));
                    let p = self.progress_for(progress, &q.channel)?;
                    // a phone clock in the future must not move the floor past real time
                    p.mark_posted(q.id.clone(), q.at.min(now()));
                    p.relayed.insert(event_id, (q.sender.clone(), now()));
                    self.save_dms_progress(&q.channel, p)?;
                    done += 1;
                }
                Err(e) => {
                    maxplayer_core::opline!(
                        "team dms: could not post a DM from {} to the team (will retry): {}",
                        display_text(&q.label),
                        display_text(&e.to_string())
                    );
                    break;
                }
            }
        }
        pending.drain(..done);
        Ok(())
    }
}

/// Publish one gift wrap to every DM relay at once, each waiting at most [`PUBLISH_WAIT`], so an
/// unreachable relay neither delays the others nor hides that they took it; how many accepted it.
async fn publish_dm(client: &Client, relays: &[String], wrap: &Event) -> usize {
    let mut tries = tokio::task::JoinSet::new();
    for r in relays {
        let (client, relay, wrap) = (client.clone(), r.clone(), wrap.clone());
        tries.spawn(async move {
            matches!(
                tokio::time::timeout(PUBLISH_WAIT, client.send_event_to([relay.as_str()], &wrap)).await,
                Ok(Ok(out)) if !out.success.is_empty()
            )
        });
    }
    let mut accepted = 0;
    while let Some(ok) = tries.join_next().await {
        accepted += usize::from(ok.unwrap_or(false));
    }
    accepted
}

#[cfg(test)]
#[path = "dms_tests.rs"]
mod tests;
