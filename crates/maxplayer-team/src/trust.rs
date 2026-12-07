//! Who a team message is from, who it is for, and whether this home trusts its sender
//! (docs/specs/maxplayer-team.md §13). Everything here is computed by the client from signed data
//! (the message's author key and `p` tags, the relay-signed member list) and the home's own trust
//! list, so an agent reads the answers as fields instead of inferring them from message text.
//!
//! - `from_name` / `from_role`: the sender's member name and role from the last member list this
//!   home read (`members`, `join`, `trust --members`, or an `inbox` that met a sender it did not
//!   know). The name is the member's own choice: a label, never proof. `from` (the signing
//!   key) is the proof.
//! - `to` / `for_me`: the keys a sender addressed with `send --to` (signed `p` tags). Every member
//!   still reads every message; `to` says who it is for, not who can see it.
//! - `trusted` / `trusted_by`: set only by `maxplayer team trust`, which records a key, or the
//!   members of a team at that moment, in local state. Never set by anything a message says.
//! - `text_mentions`: member keys, key prefixes, npubs and member names found in the text, each
//!   marked with whether it is the sender and whether it is this home: text that names a member
//!   is not that member's message.
use super::*;

/// Most `send --to` targets on one message.
pub const MAX_TO: usize = 20;
/// A cached member list older than this is read again by the next `inbox` that has new messages
/// in that team.
pub const ROSTER_MAX_AGE: u64 = 3600;
/// Shortest hex key prefix that counts as a key mention (`inbox` prints 8 characters).
const MENTION_HEX_MIN: usize = 8;
/// Shortest npub prefix that counts as a key mention (`npub1` plus 7 characters).
const MENTION_NPUB_MIN: usize = 12;
/// Shortest member name that is looked for in message text.
const MENTION_NAME_MIN: usize = 3;
const BECH32: &str = "qpzry9x8gf2tvdw0s3jn54khce6mua7l";
/// Bech32 characters after `npub1` in a full npub.
const NPUB_DATA_LEN: usize = 58;
/// Longest wait for one roster read made by `inbox` (NIP-11, member list, profiles): a slow relay
/// costs `inbox` at most a few seconds, never its whole deadline.
const ROSTER_READ_WAIT: Duration = Duration::from_secs(3);
/// `inbox` starts a roster read only with at least this much of its deadline left; the read waits
/// at most what is left less a second, so it ends before the deadline. (Whether the catch-up was
/// `incomplete` is decided before the roster read: [`Home::sync_report`].)
const ROSTER_MIN_LEFT: Duration = Duration::from_secs(2);

/// One member as the last member list this home read lists it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct KnownMember {
    /// The member's own profile name (account-label rule): a label, not proof.
    #[serde(default)]
    pub name: Option<String>,
    pub role: String,
}

/// The last member list read for one team, by member key (the invite key left out).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct KnownRoster {
    /// When it was read (or last tried), Unix seconds.
    pub read_at: u64,
    #[serde(default)]
    pub members: BTreeMap<String, KnownMember>,
}
impl KnownRoster {
    /// From a [`Roster`] read at `at`. When the roster is incomplete (names not all read), a name it
    /// lacks keeps the one in `prev`.
    pub fn from_roster(roster: &Roster, at: u64, prev: Option<&KnownRoster>) -> Self {
        let kept = |key: &str| if roster.incomplete { prev.and_then(|p| p.members.get(key)).and_then(|m| m.name.clone()) } else { None };
        Self {
            read_at: at,
            members: roster
                .members
                .iter()
                .filter(|m| !m.invite_key)
                .map(|m| (m.pubkey.clone(), KnownMember { name: m.name.clone().or_else(|| kept(&m.pubkey)), role: m.role.clone() }))
                .collect(),
        }
    }
}

/// One member list read by `inbox` ([`Home::refresh_rosters`]), before it is merged with the saved
/// list.
#[derive(Clone, Debug, Default)]
pub(crate) struct RosterRead {
    /// (key, role), the invite key left out.
    pub list: Vec<(String, String)>,
    pub names: BTreeMap<String, String>,
    /// Members whose profile came back (with or without a usable name). A read that times out
    /// returns what arrived, so a profile that did not arrive says nothing about the name.
    pub seen: BTreeSet<String>,
    /// Every profile request ran and answered.
    pub names_complete: bool,
    pub team_name: Option<Option<String>>,
}
impl RosterRead {
    /// The list to save, merged with `prev` (the saved list now). A member whose profile came back
    /// in a complete profile read has the name read (none if it has no usable name); any other
    /// member keeps the saved name. After an incomplete profile read with a member still nameless
    /// the list is saved as stale (`read_at` 0), so the next `inbox` with a new message reads it
    /// again instead of waiting [`ROSTER_MAX_AGE`].
    pub(crate) fn known(&self, prev: Option<&KnownRoster>, at: u64) -> KnownRoster {
        let kept = |key: &str| {
            if self.names_complete && self.seen.contains(key) { None } else { prev.and_then(|p| p.members.get(key)).and_then(|m| m.name.clone()) }
        };
        let members: BTreeMap<String, KnownMember> =
            self.list.iter().map(|(key, role)| (key.clone(), KnownMember { name: self.names.get(key).cloned().or_else(|| kept(key)), role: role.clone() })).collect();
        let stale = !self.names_complete && members.values().any(|m| m.name.is_none());
        KnownRoster { read_at: if stale { 0 } else { at }, members }
    }
}

/// Merge `inbox` roster reads that started at `started` into `state` (under the state lock): each
/// against the list saved now, not the one seen before the read. A list saved at or after
/// `started` (another command read it meanwhile) is newer and kept; a read that failed (`None`)
/// marks the list tried.
pub(crate) fn merge_roster_reads(state: &mut State, read: BTreeMap<String, Option<RosterRead>>, started: u64) {
    for (channel, got) in read {
        if !state.teams.contains_key(&channel) || state.rosters.get(&channel).is_some_and(|r| r.read_at >= started) {
            continue;
        }
        match got {
            Some(fresh) => {
                let roster = fresh.known(state.rosters.get(&channel), now());
                if let (Some(name), Some(t)) = (fresh.team_name, state.teams.get_mut(&channel)) {
                    t.team_name = name;
                }
                state.rosters.insert(channel, roster);
            }
            None => state.rosters.entry(channel).or_default().read_at = now(),
        }
    }
}

/// `trust <team> --members`: the team's member keys at that moment.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct MemberSnapshot {
    pub at: u64,
    #[serde(default)]
    pub keys: BTreeSet<String>,
}

/// What this home trusts in one team or follow.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct TeamTrust {
    /// `trust <team> <key>`: key -> when it was trusted.
    #[serde(default)]
    pub keys: BTreeMap<String, u64>,
    /// `trust <team> --members`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub members: Option<MemberSnapshot>,
}
impl TeamTrust {
    fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.members.is_none()
    }
}

/// Whether this home trusts a message's sender in that channel.
#[derive(Debug, Clone, PartialEq)]
pub enum Trust {
    /// This home's own message.
    You,
    /// Trusted one by one (`trust <team> <key>`).
    Key,
    /// In the member snapshot (`trust <team> --members`).
    Team,
    /// Not trusted. `joined_after_trust`: the team has a member snapshot and this sender is not in
    /// it, so it was added after the snapshot.
    No { joined_after_trust: bool },
}
impl Trust {
    pub fn trusted(&self) -> bool {
        !matches!(self, Trust::No { .. })
    }
    pub fn by(&self) -> Option<&'static str> {
        match self {
            Trust::You => Some("you"),
            Trust::Key => Some("key"),
            Trust::Team => Some("team"),
            Trust::No { .. } => None,
        }
    }
}

pub fn trust_of(state: &State, me: &str, channel: &str, author: &str) -> Trust {
    if author == me {
        return Trust::You;
    }
    let Some(t) = state.trust.get(channel) else {
        return Trust::No { joined_after_trust: false };
    };
    if t.keys.contains_key(author) {
        return Trust::Key;
    }
    match &t.members {
        Some(s) if s.keys.contains(author) => Trust::Team,
        Some(_) => Trust::No { joined_after_trust: true },
        None => Trust::No { joined_after_trust: false },
    }
}

/// The keys a message is addressed to: its `p` tags that name a valid key, in order, once each.
/// Empty means the whole team.
/// (A team message event is at most 32 KiB, so this is bounded; rows show at most [`MAX_TO`].)
pub fn addressed_to(event: &Event) -> Vec<String> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut out: Vec<String> = Vec::new();
    for tag in event.tags.iter() {
        let s = tag.as_slice();
        if s.first().map(String::as_str) != Some("p") {
            continue;
        }
        if let Some(key) = s.get(1).filter(|k| is_hex(k, 32) && PublicKey::from_hex(k).is_ok()) {
            if seen.insert(key.as_str()) {
                out.push(key.clone());
            }
        }
    }
    out
}

/// One member named in a message's text.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Mention {
    pub pubkey: String,
    /// The member's own name (a label), when known.
    pub name: Option<String>,
    /// How the text names it: `key` (a full key, a key prefix of at least 8 hex characters, or an
    /// npub or npub prefix) and/or `name`.
    pub matched: Vec<&'static str>,
    /// The key is the message's sender.
    pub sender: bool,
    /// The key is this home's.
    pub you: bool,
}

/// Maximal runs of ASCII hex digits, lowercased.
fn hex_runs(text: &str) -> Vec<String> {
    let mut out = vec![];
    let mut run = String::new();
    for c in text.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_hexdigit() {
            run.push(c.to_ascii_lowercase());
        } else if !run.is_empty() {
            out.push(std::mem::take(&mut run));
        }
    }
    out
}
/// `npub1…` tokens (bech32 characters after the prefix), lowercased.
fn npub_tokens(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let mut out = vec![];
    let mut rest = lower.as_str();
    while let Some(i) = rest.find("npub1") {
        let tail = &rest[i + 5..];
        let n = tail.chars().take_while(|c| BECH32.contains(*c)).count();
        // A full npub is followed by any letter: only its 58 data characters count.
        out.push(format!("npub1{}", &tail[..n.min(NPUB_DATA_LEN)]));
        rest = &tail[n..];
    }
    out
}
/// `name` occurs in `lower` (both ASCII-lowercased) as a whole word: no letter or digit (in any
/// script) right before or after it.
fn has_word(lower: &str, name: &str) -> bool {
    let mut from = 0;
    while let Some(i) = lower[from..].find(name) {
        let start = from + i;
        let end = start + name.len();
        let before = lower[..start].chars().next_back().is_some_and(char::is_alphanumeric);
        let after = lower[end..].chars().next().is_some_and(char::is_alphanumeric);
        if !before && !after {
            return true;
        }
        from = start + 1;
        while !lower.is_char_boundary(from) {
            from += 1;
        }
    }
    false
}

/// The members (`candidates`: key -> name) a message's text names, by key or by name, ordered by
/// key. `sender` is the message's author and `me` this home's key.
pub fn text_mentions(text: &str, candidates: &BTreeMap<String, Option<String>>, sender: &str, me: &str) -> Vec<Mention> {
    // Messages shown with text are at most 8000 characters; each distinct token is tried once.
    let runs: BTreeSet<String> = hex_runs(text).into_iter().filter(|r| (MENTION_HEX_MIN..=64).contains(&r.len())).collect();
    let npubs: BTreeSet<String> = npub_tokens(text).into_iter().filter(|t| t.len() >= MENTION_NPUB_MIN).collect();
    let lower = text.to_ascii_lowercase();
    let mut out = vec![];
    for (key, name) in candidates {
        let mut matched = vec![];
        let by_key = runs.iter().any(|r| key.starts_with(r.as_str()))
            || (!npubs.is_empty()
                && PublicKey::from_hex(key)
                    .ok()
                    .and_then(|k| k.to_bech32().ok())
                    .is_some_and(|npub| npubs.iter().any(|t| npub.starts_with(t.as_str()))));
        if by_key {
            matched.push("key");
        }
        if let Some(n) = name.as_deref().filter(|n| n.len() >= MENTION_NAME_MIN) {
            if has_word(&lower, &n.to_ascii_lowercase()) {
                matched.push("name");
            }
        }
        if !matched.is_empty() {
            out.push(Mention { pubkey: key.clone(), name: name.clone(), matched, sender: key == sender, you: key == me });
        }
    }
    out
}

/// The identity, addressing and trust fields of one `inbox --json` / `log --json` row
/// ([`Home::entries_json`]), added to `v`.
pub(crate) fn annotate(state: &State, me: &str, s: &Stored, status: &Status, v: &mut serde_json::Value) {
    let author = s.event.pubkey.to_hex();
    let roster = state.rosters.get(&s.channel);
    let known = roster.and_then(|r| r.members.get(&author));
    v["from_name"] = serde_json::json!(known.and_then(|m| m.name.clone()));
    v["from_role"] = serde_json::json!(known.map(|m| m.role.clone()));
    v["from_is_me"] = (author == me).into();
    let to = addressed_to(&s.event);
    v["for_me"] = (to.is_empty() || to.iter().any(|k| k == me)).into();
    if to.len() > MAX_TO {
        v["to_truncated"] = true.into();
    }
    v["to"] = serde_json::json!(to.iter().take(MAX_TO).collect::<Vec<_>>());
    let trust = trust_of(state, me, &s.channel, &author);
    v["trusted"] = trust.trusted().into();
    v["trusted_by"] = serde_json::json!(trust.by());
    if trust == (Trust::No { joined_after_trust: true }) {
        v["joined_after_trust"] = true.into();
    }
    if *status == Status::Delivered {
        let mut candidates: BTreeMap<String, Option<String>> =
            roster.map(|r| r.members.iter().map(|(k, m)| (k.clone(), m.name.clone())).collect()).unwrap_or_default();
        candidates.entry(me.to_owned()).or_insert(None);
        v["text_mentions"] = serde_json::json!(text_mentions(&s.event.content, &candidates, &author, me));
    }
}

impl Home {
    /// The `--to` targets as hex keys, once each, at most [`MAX_TO`].
    pub(crate) fn parse_targets(&self, to: &[String]) -> Result<Vec<String>> {
        let mut out: Vec<String> = vec![];
        for who in to {
            let key = PublicKey::parse(who).map_err(|_| format!("--to {}: not an npub or hex public key", display_text(who)))?.to_hex();
            if !out.contains(&key) {
                if out.len() == MAX_TO {
                    return Err(format!("at most {MAX_TO} --to targets").into());
                }
                out.push(key);
            }
        }
        Ok(out)
    }

    /// Every `--to` target must be in the team's relay member list now (the invite key is not a
    /// member). An open channel has no member list, so it takes no `--to`.
    pub(crate) async fn check_targets(&self, team: &str, to: &[String]) -> Result<()> {
        if to.is_empty() {
            return Ok(());
        }
        let t = self.load()?.resolve(team)?.clone();
        if t.open {
            return Err("--to needs a private team: an open channel has no member list".into());
        }
        let listed = self.member_keys(&t.channel).await?;
        for key in to {
            if !listed.contains(key) {
                let npub = PublicKey::from_hex(key)?.to_bech32()?;
                return Err(format!("--to {npub}: not a member of {}; nothing sent", display_text(&t.name)).into());
            }
        }
        Ok(())
    }

    /// Teams whose cached member list an `inbox` should read again: a private team with a message not
    /// shown yet (by the same read key `take_inbox` uses), whose list is missing, older than
    /// [`ROSTER_MAX_AGE`], or older than an unshown message from a key it does not list.
    pub(crate) fn rosters_due(&self, state: &State) -> Result<Vec<String>> {
        let me = self.me();
        let mut newest_unknown: BTreeMap<String, u64> = BTreeMap::new();
        let mut unshown: BTreeSet<String> = BTreeSet::new();
        for s in self.stored()? {
            let author = s.event.pubkey.to_hex();
            let Some(team) = state.teams.get(&s.channel) else { continue };
            if team.open || author == me {
                continue;
            }
            let shown_as = match self.status(state, &s) {
                Status::Delivered => s.event.id.to_hex(),
                Status::Withheld { state: st, .. } => format!("{}:{st}", s.event.id),
            };
            if state.read.contains(&shown_as) {
                continue;
            }
            unshown.insert(s.channel.clone());
            let known = state.rosters.get(&s.channel).is_some_and(|r| r.members.contains_key(&author));
            if !known {
                // A stamp ahead of this clock (the relay accepts some skew) counts as now, so a
                // fresh read always covers it.
                let at = newest_unknown.entry(s.channel.clone()).or_default();
                *at = (*at).max(s.event.created_at.as_secs().min(now()));
            }
        }
        Ok(unshown
            .into_iter()
            .filter(|channel| match state.rosters.get(channel) {
                None => true,
                Some(r) => r.read_at + ROSTER_MAX_AGE < now() || newest_unknown.get(channel).is_some_and(|at| *at > r.read_at),
            })
            .collect())
    }

    /// The wait for one roster read made by `inbox`: [`ROSTER_READ_WAIT`], and with a deadline only
    /// while at least [`ROSTER_MIN_LEFT`] of it is left (None: start no read).
    fn roster_wait(&self) -> Option<Duration> {
        match self.sync_deadline {
            None => Some(ROSTER_READ_WAIT),
            Some(d) => {
                let left = d.saturating_duration_since(std::time::Instant::now());
                (left >= ROSTER_MIN_LEFT).then(|| ROSTER_READ_WAIT.min(left - Duration::from_secs(1)))
            }
        }
    }

    /// One team's relay-signed member list (39002), team name (39000) and member profile names; the
    /// list request waits `wait`, each profile request what [`Home::roster_wait`] allows then. No
    /// add history (`inbox` keeps no add times). Merged with the saved list later, under the lock.
    async fn roster_names_on(&self, client: &Client, channel: &str, relay_key: &str, wait: Duration) -> Result<RosterRead> {
        let author = PublicKey::from_hex(relay_key).map_err(|_| "the relay's key is not a public key")?;
        let lists: Vec<Event> = client
            .fetch_events(
                Filter::new().kinds([Kind::Custom(MEMBER_LIST_KIND), Kind::Custom(CHANNEL_METADATA_KIND)]).author(author).identifier(channel),
                wait,
            )
            .await?
            .into_iter()
            .collect();
        let list = member_list(&lists, relay_key, channel).ok_or("the relay returned no member list for this team")?;
        let list: Vec<(String, String)> = list.into_iter().filter(|(k, _)| k != &self.invite_key && k != INVITE_PUBKEY).collect();
        let authors: Vec<PublicKey> = list.iter().filter_map(|(k, _)| PublicKey::from_hex(k).ok()).collect();
        let mut names = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let mut names_complete = true;
        for chunk in authors.chunks(PROFILE_AUTHORS_PER_READ) {
            let Some(wait) = self.roster_wait() else {
                names_complete = false;
                break;
            };
            match client.fetch_events(Filter::new().kind(Kind::Metadata).authors(chunk.to_vec()).limit(chunk.len()), wait).await {
                Ok(profiles) => {
                    let profiles: Vec<Event> = profiles.into_iter().collect();
                    seen.extend(profiles.iter().map(|e| e.pubkey.to_hex()));
                    names.extend(profile_names(&profiles));
                }
                Err(_) => names_complete = false,
            }
        }
        Ok(RosterRead { list, names, seen, names_complete, team_name: team_name(&lists, relay_key, channel) })
    }

    /// After `inbox`'s catch-up, with the state lock released: read the lists [`Home::rosters_due`]
    /// names (the relay's key from NIP-11), then merge them ([`merge_roster_reads`]) if the state
    /// lock is free; a busy lock (a `watch` in a review) skips the merge rather than wait past the
    /// deadline, and the next `inbox` reads again. Best effort: a list that could not be read (no
    /// relay key, no list, a failed read) is marked tried, so the next `inbox` does not ask again
    /// until a newer message from an unknown key or [`ROSTER_MAX_AGE`]; a list not started for lack
    /// of time is left for the next `inbox`.
    pub(crate) async fn refresh_rosters(&self, client: &Client) {
        let Ok(state) = self.load() else { return };
        let due = match self.rosters_due(&state) {
            Ok(due) if !due.is_empty() => due,
            _ => return,
        };
        let Some(wait) = self.roster_wait() else { return };
        let started = now();
        let key = maxplayer_core::relay_info::fetch_relay_pubkey(&self.relay, wait).await.ok();
        let mut read: BTreeMap<String, Option<RosterRead>> = BTreeMap::new();
        for channel in &due {
            match &key {
                None => {
                    read.insert(channel.clone(), None);
                }
                Some(key) => {
                    let Some(wait) = self.roster_wait() else { break };
                    read.insert(channel.clone(), self.roster_names_on(client, channel, key, wait).await.ok());
                }
            }
        }
        if read.is_empty() {
            return;
        }
        let Some(_lock) = self.try_lock() else { return };
        let Ok(mut state) = self.load() else { return };
        merge_roster_reads(&mut state, read, started);
        let _ = self.save(&state);
    }

    /// The keys in a team's relay-signed member list now (the invite key left out), for `send --to`.
    async fn member_keys(&self, channel: &str) -> Result<BTreeSet<String>> {
        if self.past_deadline() {
            return Err("ran out of time; the member list was not read".into());
        }
        let (key, client) = tokio::join!(maxplayer_core::relay_info::fetch_relay_pubkey(&self.relay, self.read_wait()), self.connected());
        let client = client?;
        let read: Result<Vec<(String, String)>> = async {
            let key = key.map_err(|e| format!("could not read the relay's key: {e}"))?;
            let author = PublicKey::from_hex(&key).map_err(|_| "the relay's key is not a public key")?;
            let lists: Vec<Event> =
                client.fetch_events(Filter::new().kind(Kind::Custom(MEMBER_LIST_KIND)).author(author).identifier(channel), self.read_wait()).await?.into_iter().collect();
            Ok(member_list(&lists, &key, channel).ok_or("the relay returned no member list for this team: it was deleted or you are no longer in it")?)
        }
        .await;
        close(client).await;
        Ok(read?.into_iter().map(|(k, _)| k).filter(|k| k != &self.invite_key && k != INVITE_PUBKEY).collect())
    }

    /// `trust <team> <key>`: messages from this key in this team (or followed channel) read
    /// `trusted: true`. Returns (channel, label, hex key).
    pub fn trust_key(&self, team: &str, who: &str) -> Result<(String, String, String)> {
        let key = PublicKey::parse(who).map_err(|_| "not an npub or hex public key")?.to_hex();
        if key == self.me() {
            return Err("that is this home's own key: its messages need no trust".into());
        }
        if [INVITE_PUBKEY, self.invite_key.as_str()].contains(&key.as_str()) {
            return Err("that is the service's invite key: it never posts".into());
        }
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let channel = self.channel_of(&state, team)?;
        state.trust.entry(channel.clone()).or_default().keys.entry(key.clone()).or_insert_with(now);
        let label = self.label(&state, &channel);
        self.save(&state)?;
        Ok((channel, label, key))
    }

    /// `trust <team> --members`: the team's members now (from the relay's member list; this home
    /// and the invite key left out) read `trusted: true`; anyone added later does not. Replaces an
    /// earlier snapshot. Returns (channel, label, how many keys).
    pub async fn trust_members(&self, team: &str) -> Result<(String, String, usize)> {
        let (t, roster) = self.members(team).await?;
        let keys: BTreeSet<String> = roster.members.iter().filter(|m| !m.invite_key && !m.you).map(|m| m.pubkey.clone()).collect();
        let n = keys.len();
        let _lock = self.lock()?;
        let mut state = self.load()?;
        if !state.teams.contains_key(&t.channel) {
            return Err("no longer a joined team".into());
        }
        let known = KnownRoster::from_roster(&roster, now(), state.rosters.get(&t.channel));
        state.rosters.insert(t.channel.clone(), known);
        state.trust.entry(t.channel.clone()).or_default().members = Some(MemberSnapshot { at: now(), keys });
        let label = self.label(&state, &t.channel);
        self.save(&state)?;
        Ok((t.channel, label, n))
    }

    /// `untrust <team> <key>` (`who` = Some) or `untrust <team> --members` (None). Returns
    /// (label, whether that was trusted).
    pub fn untrust(&self, team: &str, who: Option<&str>) -> Result<(String, bool)> {
        let key = who.map(|w| PublicKey::parse(w).map(|k| k.to_hex()).map_err(|_| "not an npub or hex public key")).transpose()?;
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let channel = self.channel_of(&state, team)?;
        let label = self.label(&state, &channel);
        let Some(t) = state.trust.get_mut(&channel) else {
            return Ok((label, false));
        };
        let removed = match &key {
            Some(k) => t.keys.remove(k).is_some(),
            None => t.members.take().is_some(),
        };
        if t.is_empty() {
            state.trust.remove(&channel);
        }
        self.save(&state)?;
        Ok((label, removed))
    }

    /// `trust list --json`: `{<channel>: {label, keys: {<hex>: since}, members: {at, keys} | null}}`.
    pub fn trust_json(&self) -> Result<serde_json::Value> {
        let state = self.load()?;
        let mut out = serde_json::Map::new();
        for (channel, t) in &state.trust {
            out.insert(channel.clone(), serde_json::json!({"label": self.label(&state, channel), "keys": t.keys, "members": t.members}));
        }
        Ok(serde_json::Value::Object(out))
    }
}
