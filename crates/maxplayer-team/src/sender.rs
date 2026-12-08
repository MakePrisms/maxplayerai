//! Who a team message is from (docs/specs/maxplayer-team.md §13): the sender's member name, from
//! the relay-signed member list this home last read, added to every `inbox --json` /
//! `log --json` / `team_inbox` row so an agent reads them as fields instead of inferring them from
//! message text.
//!
//! - `from_name`: the sender's member name from the last member list this home read (`members`, `join`, or an `inbox` that met a sender it did not know). The name is
//!   the member's own choice: a label, never proof. `from` (the signing key) is the proof.
//! - `from_is_me`: the row is this home's own message.
use super::*;

/// A cached member list older than this is read again by the next `inbox` that has new messages
/// in that team.
pub const ROSTER_MAX_AGE: u64 = 3600;
/// Longest wait for one roster read made by `inbox` (NIP-11, member list, profiles): a slow relay
/// costs `inbox` at most a few seconds, never its whole deadline.
const ROSTER_READ_WAIT: Duration = Duration::from_secs(3);
/// `inbox` starts a roster read only with at least this much of its deadline left; the read waits
/// at most what is left less a second, so it ends before the deadline. (Whether the catch-up was
/// `incomplete` is decided before the roster read: [`Home::sync`].)
const ROSTER_MIN_LEFT: Duration = Duration::from_secs(2);

/// One member as the last member list this home read lists it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct KnownMember {
    /// The member's own profile name (account-label rule): a label, not proof.
    #[serde(default)]
    pub name: Option<String>,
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
        let kept = |key: &str| {
            if roster.incomplete {
                prev.and_then(|p| p.members.get(key))
                    .and_then(|m| m.name.clone())
            } else {
                None
            }
        };
        Self {
            read_at: at,
            members: roster
                .members
                .iter()
                .filter(|m| !m.invite_key)
                .map(|m| {
                    (
                        m.pubkey.clone(),
                        KnownMember {
                            name: m.name.clone().or_else(|| kept(&m.pubkey)),
                        },
                    )
                })
                .collect(),
        }
    }
}

/// One member list read by `inbox` ([`Home::refresh_rosters`]), before it is merged with the saved
/// list.
#[derive(Clone, Debug, Default)]
pub(crate) struct RosterRead {
    /// Member keys, the invite key left out.
    pub list: Vec<String>,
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
            if self.names_complete && self.seen.contains(key) {
                None
            } else {
                prev.and_then(|p| p.members.get(key))
                    .and_then(|m| m.name.clone())
            }
        };
        let members: BTreeMap<String, KnownMember> = self
            .list
            .iter()
            .map(|key| {
                (
                    key.clone(),
                    KnownMember {
                        name: self.names.get(key).cloned().or_else(|| kept(key)),
                    },
                )
            })
            .collect();
        let stale = !self.names_complete && members.values().any(|m| m.name.is_none());
        KnownRoster {
            read_at: if stale { 0 } else { at },
            members,
        }
    }
}

/// Merge `inbox` roster reads that started at `started` into `state` (under the state lock): each
/// against the list saved now, not the one seen before the read. A list saved at or after
/// `started` (another command read it meanwhile) is newer and kept; a read that failed (`None`)
/// marks the list tried.
pub(crate) fn merge_roster_reads(
    state: &mut State,
    read: BTreeMap<String, Option<RosterRead>>,
    started: u64,
) {
    for (channel, got) in read {
        if !state.teams.contains_key(&channel)
            || state
                .rosters
                .get(&channel)
                .is_some_and(|r| r.read_at >= started)
        {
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

/// The sender fields of one `inbox --json` / `log --json` row ([`Home::entries_json`]), added to
/// `v`.
pub(crate) fn annotate(state: &State, me: &str, s: &Stored, v: &mut serde_json::Value) {
    let author = s.event.pubkey.to_hex();
    let known = state
        .rosters
        .get(&s.channel)
        .and_then(|r| r.members.get(&author));
    v["from_name"] = serde_json::json!(known.and_then(|m| m.name.clone()));
    v["from_is_me"] = (author == me).into();
}

impl Home {
    /// Teams whose cached member list an `inbox` should read again: a private team with a message not
    /// shown yet (by the same read key `take_inbox` uses), whose list is missing, older than
    /// [`ROSTER_MAX_AGE`], or older than an unshown message from a key it does not list.
    pub(crate) fn rosters_due(&self, state: &State) -> Result<Vec<String>> {
        let me = self.me();
        let mut newest_unknown: BTreeMap<String, u64> = BTreeMap::new();
        let mut unshown: BTreeSet<String> = BTreeSet::new();
        for s in self.stored()? {
            let author = s.event.pubkey.to_hex();
            let Some(team) = state.teams.get(&s.channel) else {
                continue;
            };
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
            let known = state
                .rosters
                .get(&s.channel)
                .is_some_and(|r| r.members.contains_key(&author));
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
                Some(r) => {
                    r.read_at + ROSTER_MAX_AGE < now()
                        || newest_unknown
                            .get(channel)
                            .is_some_and(|at| *at > r.read_at)
                }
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
                (left >= ROSTER_MIN_LEFT)
                    .then(|| ROSTER_READ_WAIT.min(left - Duration::from_secs(1)))
            }
        }
    }

    /// One team's relay-signed member list (39002), team name (39000) and member profile names; the
    /// list request waits `wait`, each profile request what [`Home::roster_wait`] allows then. No
    /// add history (`inbox` keeps no add times). Merged with the saved list later, under the lock.
    async fn roster_names_on(
        &self,
        client: &Client,
        channel: &str,
        relay_key: &str,
        wait: Duration,
    ) -> Result<RosterRead> {
        let author =
            PublicKey::from_hex(relay_key).map_err(|_| "the relay's key is not a public key")?;
        let lists: Vec<Event> = client
            .fetch_events(
                Filter::new()
                    .kinds([
                        Kind::Custom(MEMBER_LIST_KIND),
                        Kind::Custom(CHANNEL_METADATA_KIND),
                    ])
                    .author(author)
                    .identifier(channel),
                wait,
            )
            .await?
            .into_iter()
            .collect();
        let list = member_list(&lists, relay_key, channel)
            .ok_or("the relay returned no member list for this team")?;
        let list: Vec<String> = list
            .into_iter()
            .map(|(k, _)| k)
            .filter(|k| k != &self.invite_key && k != INVITE_PUBKEY)
            .collect();
        let authors: Vec<PublicKey> = list
            .iter()
            .filter_map(|k| PublicKey::from_hex(k).ok())
            .collect();
        let mut names = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let mut names_complete = true;
        for chunk in authors.chunks(PROFILE_AUTHORS_PER_READ) {
            let Some(wait) = self.roster_wait() else {
                names_complete = false;
                break;
            };
            match client
                .fetch_events(
                    Filter::new()
                        .kind(Kind::Metadata)
                        .authors(chunk.to_vec())
                        .limit(chunk.len()),
                    wait,
                )
                .await
            {
                Ok(profiles) => {
                    let profiles: Vec<Event> = profiles.into_iter().collect();
                    seen.extend(profiles.iter().map(|e| e.pubkey.to_hex()));
                    names.extend(profile_names(&profiles));
                }
                Err(_) => names_complete = false,
            }
        }
        Ok(RosterRead {
            list,
            names,
            seen,
            names_complete,
            team_name: team_name(&lists, relay_key, channel),
        })
    }

    /// After `inbox`'s catch-up, with the state lock released: read the lists [`Home::rosters_due`]
    /// names (with the relay's key from NIP-11, read with the connection), then merge them ([`merge_roster_reads`]) if the state
    /// lock is free; a busy lock (a `watch` in a review) skips the merge rather than wait past the
    /// deadline, and the next `inbox` reads again. Best effort: a list that could not be read (no
    /// relay key, no list, a failed read) is marked tried, so the next `inbox` does not ask again
    /// until a newer message from an unknown key or [`ROSTER_MAX_AGE`]; a list not started for lack
    /// of time is left for the next `inbox`.
    pub(crate) async fn refresh_rosters(&self, client: &Client, relay_key: Option<&str>) {
        let Ok(state) = self.load() else { return };
        let due = match self.rosters_due(&state) {
            Ok(due) if !due.is_empty() => due,
            _ => return,
        };
        // Out of time: nothing is read or marked tried (a relay key missing because its read ran
        // out of time is no reason to stop asking).
        if self.roster_wait().is_none() {
            return;
        }
        let started = now();
        let mut read: BTreeMap<String, Option<RosterRead>> = BTreeMap::new();
        for channel in &due {
            match relay_key {
                None => {
                    read.insert(channel.clone(), None);
                }
                Some(key) => {
                    let Some(wait) = self.roster_wait() else {
                        break;
                    };
                    read.insert(
                        channel.clone(),
                        self.roster_names_on(client, channel, key, wait).await.ok(),
                    );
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
}
