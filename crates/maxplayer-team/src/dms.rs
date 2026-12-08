//! `maxplayer team dms`: a team address people can DM from bitchat or any NIP-17 Nostr DM app.
//!
//! The home running `dms run` is the team address: its key is a member of the team. A DM (NIP-17
//! kind 14 in a NIP-59 gift wrap) from a key a member allowed with `dms allow` is posted to the
//! team as `<label> (via DM): <text>`, and the team's new delivered messages go back to every
//! allowed key as DMs. Only plain text; nothing older than the first run is sent either way.
//! Use a home of its own: `run` reads that home's inbox and marks it read.
use super::*;

/// bitchat's default relays for private messages (bitchat/Nostr/NostrRelayManager.swift).
pub const DM_RELAYS: [&str; 4] = [
    "wss://relay.damus.io",
    "wss://nos.lol",
    "wss://relay.primal.net",
    "wss://offchain.pub",
];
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
    pub fn dm_floor(&self) -> u64 {
        let newest = self.seen.iter().map(|(_, at)| *at).max().unwrap_or(0);
        self.since
            .max(self.floor)
            .max(newest.saturating_sub(WRAP_LOOKBACK))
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
}

/// A label shown to the team: 1–40 characters, no controls or invisible format characters.
pub fn validate_label(label: &str) -> Result<()> {
    let n = label.chars().count();
    if n == 0 || n > LABEL_MAX || display_text(label) != label || label.trim() != label {
        return Err(format!(
            "a label is 1–{LABEL_MAX} printable characters without leading or trailing spaces"
        )
        .into());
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
    Some(
        format!("{label} (via DM): {body}")
            .chars()
            .take(8000)
            .collect(),
    )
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
        let cut = rest[..end]
            .rfind(' ')
            .filter(|i| *i >= PART / 2)
            .unwrap_or(end);
        parts.push(rest[..cut].to_owned());
        rest = rest[cut..].trim_start_matches(' ');
    }
    parts.push(rest.to_owned());
    let n = parts.len();
    if n == 1 {
        return parts;
    }
    parts
        .into_iter()
        .enumerate()
        .map(|(i, p)| format!("({}/{n}) {p}", i + 1))
        .collect()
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
pub async fn open_dm(
    keys: &Keys,
    wrap: &Event,
    since: u64,
) -> std::result::Result<(PublicKey, EventId, u64, String), Dropped> {
    use nostr_sdk::nostr::nips::nip59::{Error as WrapError, UnwrappedGift};
    let gift = UnwrappedGift::from_gift_wrap(keys, wrap)
        .await
        .map_err(|e| match e {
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
    let label = allowed
        .and_then(|m| m.get(&sender.to_hex()))
        .ok_or(Dropped::NotAllowed)?;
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
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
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

/// A DM accepted for the team but not posted yet (the team relay refused or was unreachable).
struct Pending {
    id: String,
    at: u64,
    label: String,
    body: String,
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
        let allowed = self
            .dms_allowed()?
            .teams
            .remove(&t.channel)
            .unwrap_or_default();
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
        a.teams
            .entry(t.channel.clone())
            .or_default()
            .insert(key.to_hex(), label.to_owned());
        write_private(&self.path("dms.json"), &a)?;
        Ok((t, key))
    }
    /// Stop relaying for `who`; false when it was not allowed.
    pub fn dms_deny(&self, team: &str, who: &str) -> Result<(Team, bool)> {
        let key = PublicKey::parse(who).map_err(|_| "not a public key (npub or hex)")?;
        let _lock = self.lock()?;
        let t = self.load()?.resolve(team)?.clone();
        let mut a = self.dms_allowed()?;
        let removed = a
            .teams
            .get_mut(&t.channel)
            .is_some_and(|m| m.remove(&key.to_hex()).is_some());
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

    /// Relay DMs for one team until stopped: `relays` are where DMs are read and sent (default
    /// [`DM_RELAYS`]); the team side uses this home's relay. `log` gets one line per event.
    ///
    /// A listener task moves gift wraps from the DM relays into a queue, so a slow team relay or
    /// review never makes the relay pool drop notifications. Team reads use the same bounded
    /// review and lock waits as `watch`; each DM publish waits at most 10 s.
    pub async fn dms_run(
        &mut self,
        team: &str,
        relays: &[String],
        mut log: impl FnMut(&str),
    ) -> Result<()> {
        let t = self.private_team(team)?;
        self.review_wait = Some(WATCH_REVIEW_WAIT);
        self.lock_wait = Some(WATCH_LOCK_WAIT);
        let mut progress = self.dms_progress(&t.channel)?;
        let since = progress.since;
        let lost = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));

        let client = Client::builder().signer(self.keys.clone()).build();
        for r in relays {
            client.add_relay(r.as_str()).await?;
        }
        client.connect().await;
        let name = t.team_name.clone().unwrap_or_else(|| t.name.clone());
        let profile = Metadata::new()
            .name(format!("{name} (Maxplayer team)"))
            .about(format!("Team address of the Maxplayer team \"{name}\". DM it to talk to the team; replies come back here. Only people a member allowed can post."));
        let inbox = EventBuilder::new(Kind::InboxRelays, "").tags(
            relays
                .iter()
                .filter_map(|r| Tag::parse(["relay", r.as_str()]).ok()),
        );
        for builder in [EventBuilder::metadata(&profile), inbox] {
            match tokio::time::timeout(
                PUBLISH_WAIT,
                client.send_event_builder_to(relays.iter().map(String::as_str), builder),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => log(&format!("profile not published: {e}")),
                Err(_) => log("profile not published: timed out"),
            }
        }
        let me = self.keys.public_key();
        log(&format!(
            "team address {} for {} on {} relay(s)",
            me.to_bech32()?,
            display_text(&name),
            relays.len()
        ));

        let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(QUEUE);
        let mut notes = client.notifications();
        let lost_in_listener = lost.clone();
        let listener = tokio::spawn(async move {
            use std::sync::atomic::Ordering::Relaxed;
            let lost = lost_in_listener;
            let mut wraps_seen: BTreeSet<EventId> = BTreeSet::new();
            loop {
                match notes.recv().await {
                    Ok(RelayPoolNotification::Event { event, .. })
                        if event.kind == Kind::GiftWrap =>
                    {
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
        let filter = Filter::new()
            .kind(Kind::GiftWrap)
            .pubkey(me)
            .since(Timestamp::from(
                progress.dm_floor().saturating_sub(WRAP_LOOKBACK),
            ));
        client.subscribe(filter, None).await?;

        let mut limit = RateLimit::default();
        let mut pending: Vec<Pending> = vec![];
        let mut tick = tokio::time::interval(POLL);
        let result: Result<()> = loop {
            tokio::select! {
                wrap = rx.recv() => {
                    let Some(wrap) = wrap else { break Err("the DM relay listener stopped".into()) };
                    let (sender, id, at, text) = match open_dm(&self.keys, &wrap, progress.dm_floor()).await {
                        Ok(dm) => dm,
                        Err(Dropped::Forged) => { log("dropped a DM whose seal and rumor authors differ"); continue }
                        Err(_) => continue,
                    };
                    let id = id.to_hex();
                    if progress.posted(&id) || pending.iter().any(|p| p.id == id) {
                        continue;
                    }
                    let allowed = self.dms_allowed()?;
                    match admit_dm(allowed.teams.get(&t.channel), &mut limit, &sender, &text, now()) {
                        Ok(_) if pending.len() >= QUEUE => {
                            lost.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        Ok(body) => {
                            let label = allowed.teams[&t.channel][&sender.to_hex()].clone();
                            pending.push(Pending { id, at, label, body });
                        }
                        Err(Dropped::NotAllowed) => log(&format!("dropped a DM from {} (not allowed)", short(&sender.to_hex()))),
                        Err(Dropped::RateLimited(l)) => log(&format!("dropped a DM from {} (over {RATE} a minute)", display_text(&l))),
                        Err(_) => {}
                    }
                    self.post_pending(&t.channel, &mut pending, &mut progress, &mut log).await?;
                }
                _ = tick.tick() => {
                    let dropped = lost.swap(0, std::sync::atomic::Ordering::Relaxed);
                    if dropped > 0 {
                        log(&format!("dropped {dropped} DM(s): the queue was full (the team relay is slow or down)"));
                    }
                    self.post_pending(&t.channel, &mut pending, &mut progress, &mut log).await?;
                    let synced = self.sync().await;
                    if let Err(e) = synced.result {
                        log(&format!("could not check the team relay: {}", display_text(&e.to_string())));
                    }
                    let state = self.load()?;
                    let rows = self.take_inbox(|rows| Ok(rows.to_vec()))?;
                    let allowed: Vec<String> = self.dms_allowed()?.teams.get(&t.channel).map(|m| m.keys().cloned().collect()).unwrap_or_default();
                    for (s, status) in rows {
                        if s.channel != t.channel || status != Status::Delivered || s.event.created_at.as_secs() < since {
                            continue;
                        }
                        let from = s.event.pubkey.to_hex();
                        let text = phone_text(state.member_name(&t.channel, &from), &from, &s.event.content);
                        for key in &allowed {
                            let Ok(receiver) = PublicKey::from_hex(key) else { continue };
                            let wraps = match dm_wraps(&self.keys, receiver, &text, now()).await {
                                Ok(w) => w,
                                Err(e) => { log(&format!("could not wrap a DM for {}: {e}", short(key))); continue }
                            };
                            let mut sent = 0;
                            for w in &wraps {
                                let publish = client.send_event_to(relays.iter().map(String::as_str), w);
                                if matches!(tokio::time::timeout(PUBLISH_WAIT, publish).await, Ok(Ok(_))) {
                                    sent += 1;
                                }
                            }
                            log(&format!("DM -> {} ({sent}/{} part(s) sent)", short(key), wraps.len()));
                        }
                    }
                }
            }
        };
        listener.abort();
        client.shutdown().await;
        result
    }

    /// Post queued DMs to the team in order; stop at the first failure and keep the rest queued.
    async fn post_pending(
        &self,
        channel: &str,
        pending: &mut Vec<Pending>,
        progress: &mut Progress,
        log: &mut impl FnMut(&str),
    ) -> Result<()> {
        let mut done = 0;
        for p in pending.iter() {
            match self.send(channel, &p.body).await {
                Ok(_) => {
                    log(&format!("team <- {}", display_text(&p.label)));
                    // a phone clock in the future must not move the floor past real time
                    progress.mark_posted(p.id.clone(), p.at.min(now()));
                    done += 1;
                }
                Err(e) => {
                    log(&format!(
                        "could not post a DM from {} to the team (will retry): {}",
                        display_text(&p.label),
                        display_text(&e.to_string())
                    ));
                    break;
                }
            }
        }
        if done > 0 {
            pending.drain(..done);
            self.save_dms_progress(channel, progress)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "dms_tests.rs"]
mod tests;
