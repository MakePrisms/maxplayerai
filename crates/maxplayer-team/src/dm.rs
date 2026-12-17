//! One-to-one Buzz DMs with this home's key (docs/specs/maxplayer-team.md §14). A person opens a
//! DM with the agent's key in Buzz; the relay then signs a membership notice (44100) naming each
//! participant and the DM's channel metadata (39000, `["t", "dm"]`, one `p` tag per member).
//! A DM is found from those relay-signed events only, never from what a message says, and only
//! when its newest metadata lists exactly this key and one other. Its messages are read like a
//! follow of that other key: only that key's kind-9 posts in the channel are admitted, and each is
//! screened like a team message before it is shown. A DM grants nothing: it has no repo, no
//! invite, no settings, and the other participant gets no authority over this agent.
use super::*;

/// The channel type Buzz tags a DM's metadata and membership notices with (`["t", "dm"]`).
pub const DM_CHANNEL_TYPE: &str = "dm";
/// A DM's local label is this prefix and the first 8 hex characters of the other key.
pub const DM_LABEL_PREFIX: &str = "dm:";
/// Most DM channels whose metadata one request reads.
const DM_METADATA_PER_READ: usize = 100;

/// A one-to-one DM this key is in.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Dm {
    pub channel: String,
    /// The other participant's hex key: the only key whose messages are read.
    pub peer: String,
    /// The other participant's own profile name under the account-label rule ([`profile_names`]),
    /// as read when the DM was found: a label, not proof of who it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_name: Option<String>,
}
impl Dm {
    /// `dm:<first 8 hex of the other key>`.
    pub fn label(&self) -> String {
        format!("{DM_LABEL_PREFIX}{}", short(&self.peer))
    }
}

/// The newest relay-signed membership notice naming `me`, per channel: `true` when it is a
/// removal. A notice another key signed, one that fails its signature, or one naming someone
/// else is ignored; an add in the same second as a removal wins.
pub(crate) fn newest_notices(events: &[Event], relay_pubkey: &str, me: &str) -> BTreeMap<String, bool> {
    let mut newest: BTreeMap<String, (Timestamp, bool)> = BTreeMap::new();
    for e in events {
        let removed = match e.kind {
            Kind::Custom(MEMBER_REMOVED_NOTICE_KIND) => true,
            Kind::Custom(MEMBER_ADDED_NOTICE_KIND) => false,
            _ => continue,
        };
        let names_me = e.tags.iter().any(|t| t.as_slice().first().map(String::as_str) == Some("p") && t.as_slice().get(1).map(String::as_str) == Some(me));
        if e.pubkey.to_hex() != relay_pubkey || !names_me || e.verify().is_err() {
            continue;
        }
        let Some(channel) = tag_value(e, "h") else { continue };
        let entry = newest.entry(channel).or_insert((e.created_at, removed));
        if e.created_at > entry.0 || (e.created_at == entry.0 && !removed) {
            *entry = (e.created_at, removed);
        }
    }
    newest.into_iter().map(|(channel, (_, removed))| (channel, removed)).collect()
}

/// What the newest relay-signed metadata (39000) of `channel` says about a DM with `me`: `None`
/// when there is no such metadata; `Some(None)` when it is not a one-to-one DM with `me` (not a
/// DM, archived, `me` not in it, more or fewer than two members, or the other member is an
/// invite key); `Some(Some(peer))` with the other member's hex key otherwise. Signatures are
/// checked ([`newest_metadata`]).
pub fn dm_peer(metadata: &[Event], relay_pubkey: &str, channel: &str, me: &str, invite_keys: &[&str]) -> Option<Option<String>> {
    let newest = newest_metadata(metadata, relay_pubkey, channel)?;
    let has = |name: &str, value: &str| {
        newest.tags.iter().any(|t| t.as_slice().first().map(String::as_str) == Some(name) && t.as_slice().get(1).map(String::as_str) == Some(value))
    };
    if !has("t", DM_CHANNEL_TYPE) || has("archived", "true") {
        return Some(None);
    }
    let mut members = BTreeSet::new();
    for t in newest.tags.iter() {
        let s = t.as_slice();
        if s.first().map(String::as_str) != Some("p") {
            continue;
        }
        match s.get(1) {
            Some(k) if is_hex(k, 32) => {
                members.insert(k.clone());
            }
            // A member the client cannot read: not a DM it can vouch for.
            _ => return Some(None),
        }
    }
    if members.len() != 2 || !members.remove(me) {
        return Some(None);
    }
    let peer = members.into_iter().next().expect("two members, one of them me");
    if invite_keys.contains(&peer.as_str()) {
        return Some(None);
    }
    Some(Some(peer))
}

impl State {
    /// A DM by its label (`dm:<prefix>`, the prefix at least 8 hex characters of the other key),
    /// channel id, or the other participant's hex key or npub. `None` when nothing names a DM.
    pub fn resolve_dm(&self, query: &str) -> Option<Result<&Dm>> {
        let query = query.trim();
        let peer = PublicKey::parse(query).ok().map(|k| k.to_hex());
        let prefix = query.strip_prefix(DM_LABEL_PREFIX).filter(|p| p.len() >= 8 && p.bytes().all(|b| b.is_ascii_hexdigit()));
        let hits: Vec<&Dm> = self
            .dms
            .values()
            .filter(|d| {
                d.channel == query || peer.as_deref() == Some(d.peer.as_str()) || prefix.is_some_and(|p| d.peer.starts_with(&p.to_ascii_lowercase()))
            })
            .collect();
        match hits.as_slice() {
            [] if prefix.is_some() => Some(Err(format!("no DM labelled {}; run `maxplayer team list`", display_text(query)).into())),
            [] => None,
            [one] => Some(Ok(one)),
            _ => Some(Err("several DMs match; use the channel id".into())),
        }
    }
    /// Forget a DM the relay says this key is no longer in, or that stopped being one-to-one:
    /// its read position goes with it. A channel that is not a DM is left alone.
    pub(crate) fn forget_dm(&mut self, channel: &str) -> bool {
        if self.dms.remove(channel).is_none() {
            return false;
        }
        self.cursors.remove(channel);
        true
    }
}

impl Home {
    /// Bring `state.dms` up to date from the relay's own events: its membership notices naming this
    /// key for DM channels, then the newest metadata of every DM channel this key is in now or was
    /// known to be in. A DM whose newest notice is a removal, or whose metadata no longer shows a
    /// one-to-one DM with this key, is forgotten; one whose metadata could not be read stays as it
    /// was (a new one waits for the next read). Returns the DMs found now that were not known.
    /// Best effort: without the relay's key, past the deadline or when a read fails, nothing new is
    /// added and the catch-up goes on.
    pub(crate) async fn discover_dms(&self, client: &Client, state: &mut State, relay_key: Option<&str>) -> Vec<Dm> {
        let Some(author) = relay_key.and_then(|k| PublicKey::from_hex(k).ok()) else { return vec![] };
        if self.past_deadline() {
            return vec![];
        }
        let (relay_hex, me) = (author.to_hex(), self.me());
        let notices = Filter::new()
            .kinds([Kind::Custom(MEMBER_ADDED_NOTICE_KIND), Kind::Custom(MEMBER_REMOVED_NOTICE_KIND)])
            .author(author)
            .pubkey(self.keys.public_key())
            .custom_tag(SingleLetterTag::lowercase(Alphabet::T), DM_CHANNEL_TYPE)
            .limit(MEMBER_NOTICES_READ);
        let Ok(notices) = client.fetch_events(notices, self.read_wait()).await else { return vec![] };
        let notices: Vec<Event> = notices.into_iter().collect();
        let mut candidates = BTreeSet::new();
        for (channel, removed) in newest_notices(&notices, &relay_hex, &me) {
            if removed {
                state.forget_dm(&channel);
            } else {
                candidates.insert(channel);
            }
        }
        candidates.extend(state.dms.keys().cloned());
        let follows: BTreeSet<String> = self.follows(state).into_iter().map(|f| f.channel).collect();
        // A followed channel is not taken up as a DM, but a DM already known is still checked (and
        // forgotten when the relay says so) even if it was followed since.
        candidates.retain(|c| review::repo_id(c).is_some() && !state.teams.contains_key(c) && (!follows.contains(c) || state.dms.contains_key(c)));
        let candidates: Vec<String> = candidates.into_iter().collect();
        let mut metadata: Vec<Event> = vec![];
        for chunk in candidates.chunks(DM_METADATA_PER_READ) {
            if self.past_deadline() {
                return vec![];
            }
            let filter = Filter::new().kind(Kind::Custom(CHANNEL_METADATA_KIND)).author(author).identifiers(chunk.to_vec());
            match client.fetch_events(filter, self.read_wait()).await {
                Ok(events) => metadata.extend(events),
                Err(_) => return vec![],
            }
        }
        let invite_keys = [INVITE_PUBKEY, self.invite_key.as_str()];
        let mut found = vec![];
        for channel in candidates {
            match dm_peer(&metadata, &relay_hex, &channel, &me, &invite_keys) {
                None => {}
                Some(None) => {
                    state.forget_dm(&channel);
                }
                Some(Some(peer)) => {
                    if state.dms.get(&channel).is_some_and(|d| d.peer == peer) {
                        continue;
                    }
                    // A one-to-one DM keeps its two members; if the relay ever names another, start
                    // over rather than carry the old reader position across.
                    state.forget_dm(&channel);
                    let dm = Dm { channel: channel.clone(), peer, peer_name: None };
                    state.dms.insert(channel, dm.clone());
                    found.push(dm);
                }
            }
        }
        // The new peers' own names, best effort (one read).
        let peers: Vec<PublicKey> = found.iter().filter_map(|d| PublicKey::from_hex(&d.peer).ok()).collect();
        if !peers.is_empty() && !self.past_deadline() {
            let filter = Filter::new().kind(Kind::Metadata).authors(peers.clone()).limit(peers.len());
            if let Ok(profiles) = client.fetch_events(filter, self.read_wait()).await {
                let names = profile_names(&profiles.into_iter().collect::<Vec<_>>());
                for d in &mut found {
                    d.peer_name = names.get(&d.peer).cloned();
                    if let Some(stored) = state.dms.get_mut(&d.channel) {
                        stored.peer_name = d.peer_name.clone();
                    }
                }
            }
        }
        found
    }

    /// `list --json` rows for DMs: `{channel, label, peer, npub, peer_name}`.
    pub(crate) fn dms_json(state: &State) -> serde_json::Value {
        state
            .dms
            .values()
            .map(|d| {
                serde_json::json!({
                    "channel": d.channel,
                    "label": d.label(),
                    "peer": d.peer,
                    "npub": PublicKey::from_hex(&d.peer).ok().and_then(|k| k.to_bech32().ok()),
                    "peer_name": d.peer_name,
                })
            })
            .collect()
    }
}
