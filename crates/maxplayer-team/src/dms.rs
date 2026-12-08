//! \`maxplayer team dms\`: a team address people can DM from bitchat or any NIP-17 Nostr DM app.
//!
//! The home running \`dms run\` is the team address: its key is a member of the team. A DM (NIP-17
//! kind 14 in a NIP-59 gift wrap) from a key a member allowed with \`dms allow\` is posted to the
//! team as \`<label> (via DM): <text>\`, and the team's new delivered messages go back to every
//! allowed key as DMs. Only plain text; nothing older than the first run is sent either way.
//! Use a home of its own: \`run\` reads that home's inbox and marks it read.
use super::*;

/// bitchat's default relays for private messages (bitchat/Nostr/NostrRelayManager.swift).
pub const DM_RELAYS: [&str; 4] = ["wss://relay.damus.io", "wss://nos.lol", "wss://relay.primal.net", "wss://offchain.pub"];
/// bitchat 2.1 cuts a plain NIP-17 DM at 255 characters; longer messages go as numbered parts.
pub const PART: usize = 240;
/// Messages one allowed key can post to the team per minute; more are dropped.
pub const RATE: u32 = 20;
/// A label is what the team sees in front of a DM: 1–40 characters.
pub const LABEL_MAX: usize = 40;
/// NIP-59 gift wraps carry a created_at up to two days in the past.
const WRAP_LOOKBACK: u64 = 3 * 86400;
/// How far back a restart re-reads (rumor ids seen in that window are skipped).
const RESTART_OVERLAP: u64 = 600;
const POLL: Duration = Duration::from_secs(4);
const SEEN_MAX: usize = 4000;

/// \`team/dms.json\`: per team channel, allowed keys (hex) and their labels.
#[derive(Serialize, Deserialize, Default)]
pub struct Allowed {
    #[serde(default)]
    pub teams: BTreeMap<String, BTreeMap<String, String>>,
}

/// \`team/dms-<channel>.json\`: where a restart picks up.
#[derive(Serialize, Deserialize, Default)]
struct Progress {
    /// Messages (either way) created before this are never sent.
    since: u64,
    /// Rumor ids already posted to the team, oldest first.
    #[serde(default)]
    seen: Vec<String>,
}

/// Why a DM was not posted.
#[derive(Debug, PartialEq)]
pub enum Dropped {
    NotADm,
    Forged,
    Old,
    Empty,
    NotAllowed(String),
    RateLimited(String),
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
pub fn team_text(label: &str, text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Some(format!("{label} (via DM): {text}").chars().take(8000).collect())
}

/// One message as DM parts of at most [\`PART\`] characters plus a \`(i/n) \` prefix, cut at a space
/// where there is one in the second half of the part.
pub fn dm_parts(text: &str) -> Vec<String> {
    let mut parts = vec![];
    let mut rest: Vec<char> = text.chars().collect();
    while rest.len() > PART {
        let cut = rest[..PART].iter().rposition(|c| *c == ' ').filter(|i| *i >= PART / 2).unwrap_or(PART);
        parts.push(rest[..cut].iter().collect::<String>());
        rest = rest[cut..].iter().copied().skip_while(|c| *c == ' ').collect();
    }
    parts.push(rest.into_iter().collect());
    let n = parts.len();
    if n == 1 {
        return parts;
    }
    parts.into_iter().enumerate().map(|(i, p)| format!("({}/{n}) {p}", i + 1)).collect()
}

/// At most [\`RATE\`] posts per key per minute.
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

/// Open one gift wrap addressed to \`keys\`: the sender and text of a NIP-17 DM (kind 14) whose
/// rumor author is the key that signed the seal, created at or after \`since\`.
pub async fn open_dm(keys: &Keys, wrap: &Event, since: u64) -> std::result::Result<(PublicKey, EventId, String), Dropped> {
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
    Ok((gift.sender, id, rumor.content))
}

/// The gift wraps for one message to \`receiver\`, one per part; part i's rumor is dated \`at + i\` so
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

impl Home {
    fn dms_allowed(&self) -> Result<Allowed> {
        read_or_default(&self.path("dms.json"))
    }
    /// The joined (private) team and its allowed keys with labels.
    pub fn dms_list(&self, team: &str) -> Result<(Team, BTreeMap<String, String>)> {
        let t = self.load()?.resolve(team)?.clone();
        let allowed = self.dms_allowed()?.teams.remove(&t.channel).unwrap_or_default();
        Ok((t, allowed))
    }
    /// Allow \`who\` (npub or hex) to DM the team; the team sees \`label\` in front of its messages.
    pub fn dms_allow(&self, team: &str, who: &str, label: &str) -> Result<(Team, PublicKey)> {
        validate_label(label)?;
        let key = PublicKey::parse(who).map_err(|_| "not a public key (npub or hex)")?;
        let _lock = self.lock()?;
        let t = self.load()?.resolve(team)?.clone();
        if t.open {
            return Err("DMs work for private teams only".into());
        }
        if key == self.keys.public_key() {
            return Err("that is this home's own key".into());
        }
        let mut a = self.dms_allowed()?;
        a.teams.entry(t.channel.clone()).or_default().insert(key.to_hex(), label.to_owned());
        write_private(&self.path("dms.json"), &a)?;
        Ok((t, key))
    }
    /// Stop relaying for \`who\`; false when it was not allowed.
    pub fn dms_deny(&self, team: &str, who: &str) -> Result<(Team, bool)> {
        let key = PublicKey::parse(who).map_err(|_| "not a public key (npub or hex)")?;
        let _lock = self.lock()?;
        let t = self.load()?.resolve(team)?.clone();
        let mut a = self.dms_allowed()?;
        let removed = a.teams.get_mut(&t.channel).is_some_and(|m| m.remove(&key.to_hex()).is_some());
        write_private(&self.path("dms.json"), &a)?;
        Ok((t, removed))
    }

    /// Relay DMs for one team until stopped: \`relays\` are where DMs are read and sent (default
    /// [\`DM_RELAYS\`]); the team side uses this home's relay. \`log\` gets one line per event.
    pub async fn dms_run(&self, team: &str, relays: &[String], mut log: impl FnMut(&str)) -> Result<()> {
        let t = self.load()?.resolve(team)?.clone();
        if t.open {
            return Err("DMs work for private teams only".into());
        }
        let progress_path = self.path(&format!("dms-{}.json", t.channel));
        let mut progress: Progress = read_or_default(&progress_path)?;
        let first = progress.since == 0;
        if first {
            progress.since = now();
        }
        let mut seen: BTreeSet<String> = progress.seen.iter().cloned().collect();
        let since = progress.since;

        let client = Client::builder().signer(self.keys.clone()).build();
        for r in relays {
            client.add_relay(r.as_str()).await?;
        }
        client.connect().await;
        let name = t.team_name.clone().unwrap_or_else(|| t.name.clone());
        let profile = Metadata::new()
            .name(format!("{name} (Maxplayer team)"))
            .about(format!("Team address of the Maxplayer team \"{name}\". DM it to talk to the team; replies come back here. Only people a member allowed can post."));
        let inbox = EventBuilder::new(Kind::InboxRelays, "").tags(relays.iter().filter_map(|r| Tag::parse(["relay", r.as_str()]).ok()));
        for builder in [EventBuilder::metadata(&profile), inbox] {
            if let Err(e) = client.send_event_builder_to(relays.iter().map(String::as_str), builder).await {
                log(&format!("profile not published: {e}"));
            }
        }
        let me = self.keys.public_key();
        log(&format!("team address {} for {} on {} relay(s)", me.to_bech32()?, display_text(&name), relays.len()));

        let filter = Filter::new().kind(Kind::GiftWrap).pubkey(me).since(Timestamp::from(since.saturating_sub(WRAP_LOOKBACK)));
        let mut notes = client.notifications();
        client.subscribe(filter, None).await?;
        let mut limit = RateLimit::default();
        let mut wraps_seen: BTreeSet<EventId> = BTreeSet::new();
        let mut tick = tokio::time::interval(POLL);
        loop {
            tokio::select! {
                note = notes.recv() => {
                    let event = match note {
                        Ok(RelayPoolNotification::Event { event, .. }) => event,
                        Ok(RelayPoolNotification::Shutdown) => return Err("relay pool shut down".into()),
                        Ok(_) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => { log(&format!("missed {n} relay notifications")); continue }
                        Err(e) => return Err(e.into()),
                    };
                    if event.kind != Kind::GiftWrap || !wraps_seen.insert(event.id) {
                        continue;
                    }
                    let (sender, id, text) = match open_dm(&self.keys, &event, since).await {
                        Ok(dm) => dm,
                        Err(Dropped::Forged) => { log("dropped a DM whose seal and rumor authors differ"); continue }
                        Err(_) => continue,
                    };
                    if !seen.insert(id.to_hex()) {
                        continue;
                    }
                    progress.seen.push(id.to_hex());
                    let label = match self.dms_allowed()?.teams.get(&t.channel).and_then(|m| m.get(&sender.to_hex())) {
                        Some(l) => l.clone(),
                        None => { log(&format!("dropped a DM from {} (not allowed)", short(&sender.to_hex()))); continue }
                    };
                    if !limit.admit(&sender.to_hex(), now()) {
                        log(&format!("dropped a DM from {} (over {RATE} a minute)", display_text(&label)));
                        continue;
                    }
                    let Some(body) = team_text(&label, &text) else { continue };
                    match self.send(&t.channel, &body).await {
                        Ok(_) => log(&format!("team <- {}", display_text(&label))),
                        Err(e) => log(&format!("could not post a DM from {} to the team: {}", display_text(&label), display_text(&e.to_string()))),
                    }
                    self.save_progress(&progress_path, &mut progress, &mut seen)?;
                }
                _ = tick.tick() => {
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
                        let who = state.member_name(&t.channel, &from).map(str::to_owned).unwrap_or_else(|| short(&from).to_owned());
                        let text = format!("{}: {}", display_text(&who), s.event.content);
                        for key in &allowed {
                            let Ok(receiver) = PublicKey::from_hex(key) else { continue };
                            let wraps = dm_wraps(&self.keys, receiver, &text, now()).await?;
                            let mut sent = 0;
                            for w in &wraps {
                                if client.send_event_to(relays.iter().map(String::as_str), w).await.is_ok() {
                                    sent += 1;
                                }
                            }
                            log(&format!("DM -> {} ({sent}/{} part(s) sent)", short(key), wraps.len()));
                        }
                    }
                    self.save_progress(&progress_path, &mut progress, &mut seen)?;
                }
            }
        }
    }
    fn save_progress(&self, path: &Path, progress: &mut Progress, seen: &mut BTreeSet<String>) -> Result<()> {
        if progress.seen.len() > SEEN_MAX {
            let drop = progress.seen.len() - SEEN_MAX;
            for id in progress.seen.drain(..drop) {
                seen.remove(&id);
            }
        }
        let keep = progress.since;
        progress.since = keep.max(now().saturating_sub(RESTART_OVERLAP));
        let result = write_private(path, progress);
        progress.since = keep;
        result
    }
}

#[cfg(test)]
#[path = "dms_tests.rs"]
mod tests;
