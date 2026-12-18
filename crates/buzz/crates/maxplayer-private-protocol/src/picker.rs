//! Native Buzz picker rules shared by relay and buyer. No ACL writes.
//! Run under the channel membership transaction. The host must pin a unique
//! community/channel pair, classify known service keys before normal membership
//! handling (including offline services), and never fall through on rejection.
//! A bot row belongs only in authorized Buzz views, never in membership storage.
use crate::{Error, Result, strict_json};
use nostr::{Event, EventId, PublicKey, Timestamp};
use std::collections::{BTreeMap, BTreeSet};

pub const ADD: u16 = 9000;
pub const REMOVE: u16 = 9001;

/// Additional discovery constraints, not a payment authorization. The caller
/// selects the latest heartbeat per key (including retractions) before filtering.
pub fn available(beat: &Event, now: Timestamp) -> bool {
    matches_listing(beat, now, false) && beat.verify().is_ok()
}

/// The buyer supplies the expected key from its own pairing, never a name
/// or a key copied from the received advertisement.
pub fn paired_available(beat: &Event, now: Timestamp, expected: PublicKey) -> bool {
    beat.pubkey == expected && matches_listing(beat, now, true) && beat.verify().is_ok()
}

fn matches_listing(beat: &Event, now: Timestamp, paired: bool) -> bool {
    if beat.kind.as_u16() != 30340
        || beat.created_at > now
        || now.as_secs() - beat.created_at.as_secs() > 600
        || beat.tags.len() > 128
        || !beat.content.is_empty()
    {
        return false;
    }
    for (key, value) in [
        ("d", "maxplayer-seller"),
        ("v", "1"),
        ("t", "maxplayer"),
        ("accepting", "y"),
        ("rate", "0"),
        ("takes_payment", "none"),
        ("admits_targeted", if paired { "named" } else { "open" }),
        ("buzz-reply-v1", if paired { "paired" } else { "y" }),
    ] {
        let mut rows = beat
            .tags
            .iter()
            .map(|t| t.as_slice())
            .filter(|row| row.first().is_some_and(|k| k == key));
        if !matches!(rows.next(),Some([_,v]) if v==value) || rows.next().is_some() {
            return false;
        }
    }
    if paired {
        let mut pool = beat
            .tags
            .iter()
            .map(|t| t.as_slice())
            .filter(|row| row.first().is_some_and(|k| k == "admits_pool"));
        return matches!(pool.next(),Some([_,v]) if v=="closed") && pool.next().is_none();
    }
    true
}

/// Point-in-time view built from latest signed records, not from name-search
/// results. Reserve ordinary member names too. Rebuild when listings change.
pub struct Directory<'a> {
    pairing: Option<(PublicKey, PublicKey)>,
    ambiguous: BTreeSet<String>,
    entries: BTreeMap<PublicKey, (String, &'a Event, Timestamp)>,
}
impl<'a> Directory<'a> {
    pub fn new(
        records: impl IntoIterator<Item = (&'a Event, &'a Event)>,
        reserved: impl IntoIterator<Item = &'a str>,
        now: Timestamp,
    ) -> Self {
        Self::build(records, reserved, now, None)
    }

    /// Dedicated view for one locally authorized buyer/seller pair. It never
    /// falls back to open discovery, even for the same key.
    pub fn paired(
        records: impl IntoIterator<Item = (&'a Event, &'a Event)>,
        reserved: impl IntoIterator<Item = &'a str>,
        now: Timestamp,
        buyer: PublicKey,
        seller: PublicKey,
    ) -> Self {
        Self::build(records, reserved, now, Some((buyer, seller)))
    }
    pub fn pairing(&self) -> Option<(PublicKey, PublicKey)> {
        self.pairing
    }

    fn build(
        records: impl IntoIterator<Item = (&'a Event, &'a Event)>,
        reserved: impl IntoIterator<Item = &'a str>,
        now: Timestamp,
        pairing: Option<(PublicKey, PublicKey)>,
    ) -> Self {
        let mut entries: BTreeMap<PublicKey, (String, &Event, Timestamp)> = BTreeMap::new();
        let mut used: BTreeSet<String> =
            reserved.into_iter().map(str::to_ascii_lowercase).collect();
        let mut ambiguous = BTreeSet::new();
        let mut seen = BTreeMap::new();
        for (profile, beat) in records {
            let key = profile.pubkey;
            // Do not let iteration order choose between two signed versions,
            // even when one is an opt-out or both share a timestamp.
            if pairing.is_some_and(|(buyer, seller)| seller != key || buyer == seller)
                || beat.pubkey != key
                || beat.kind.as_u16() != 30340
                || profile.kind.as_u16() != 0
                || profile.content.len() > 16384
                || beat.tags.len() > 128
                || beat.content.len() > 16384
                || profile.verify().is_err()
                || beat.verify().is_err()
            {
                continue;
            }
            let version = (profile.id, beat.id);
            if let Some(previous) = seen.insert(key, version) {
                if previous != version {
                    entries.remove(&key);
                }
                continue;
            }
            if profile.created_at > now
                || !matches_listing(beat, now, pairing.is_some())
                || strict_json::validate(profile.content.as_bytes()).is_err()
            {
                continue;
            }
            let Ok(meta) = serde_json::from_str::<serde_json::Value>(&profile.content) else {
                continue;
            };
            let Some(handle) = meta
                .get("display_name")
                .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                .or_else(|| meta.get("name"))
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            if !valid_handle(handle) {
                continue;
            }
            entries.insert(key, (handle.to_owned(), profile, beat.created_at));
        }
        // Name collisions suppress discovery, never the key of an existing link.
        for (handle, _, _) in entries.values() {
            let name = handle.to_ascii_lowercase();
            if !used.insert(name.clone()) {
                ambiguous.insert(name);
            }
        }
        Self {
            pairing,
            entries,
            ambiguous,
        }
    }

    fn unique(&self, key: PublicKey, now: Timestamp) -> Option<(&str, &'a Event)> {
        self.get(key, now)
            .filter(|(name, _)| !self.ambiguous.contains(&name.to_ascii_lowercase()))
    }

    pub fn get(&self, key: PublicKey, now: Timestamp) -> Option<(&str, &'a Event)> {
        let (name, profile, at) = self.entries.get(&key)?;
        (*at <= now && now.as_secs() - at.as_secs() <= 600).then_some((name.as_str(), *profile))
    }

    /// Return original kind-0 events for Buzz prefix searches, not rewritten profiles.
    pub fn search(&self, prefix: &str, limit: usize, now: Timestamp) -> Vec<&'a Event> {
        if prefix.len() > 64 {
            return vec![];
        }
        let prefix = prefix.to_ascii_lowercase();
        self.entries
            .keys()
            .filter_map(|key| self.unique(*key, now))
            .filter(|(name, _)| name.to_ascii_lowercase().starts_with(&prefix))
            .take(limit.min(50))
            .map(|(_, e)| e)
            .collect()
    }
}

/// Trusted inputs from the authenticated private-channel transaction, never
/// deserialized from the client. An absent permission must fail closed.
pub struct Access<'a> {
    pub community: PublicKey,
    pub channel: &'a str,
    pub actor: PublicKey,
    pub may_manage: bool,
    pub members: &'a BTreeSet<PublicKey>,
}

fn valid_handle(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

fn valid_channel(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(&c),
        })
}

/// Persist per (community, channel, seller), including removal tombstones.
/// The activation event id is the generation token. A re-add gets a new id.
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    community: PublicKey,
    channel: String,
    seller: PublicKey,
    last: EventId,
    stamp: Option<(u64, u16)>,
    pinned: Option<String>,
    active: Option<EventId>,
}
// A structurally valid link is not proof of authorization. Load only
// from trusted local storage and check against the current Access snapshot.
impl<'de> serde::Deserialize<'de> for Link {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Saved {
            community: PublicKey,
            channel: String,
            seller: PublicKey,
            last: EventId,
            stamp: Option<(u64, u16)>,
            pinned: Option<String>,
            active: Option<EventId>,
        }
        let Saved {
            community,
            channel,
            seller,
            last,
            stamp,
            pinned,
            active,
        } = Saved::deserialize(d)?;
        let zero = EventId::from_byte_array([0; 32]);
        if !valid_channel(&channel)
            || stamp.is_some_and(|(_, ms)| ms > 999)
            || stamp.is_some() != (last != zero)
            || active.is_some() != pinned.is_some()
            || active == Some(zero)
            || (active.is_some() && stamp.is_none())
            || pinned.as_deref().is_some_and(|s| !valid_handle(s))
        {
            return Err(serde::de::Error::custom("invalid stored expert link"));
        }
        Ok(Self {
            community,
            channel,
            seller,
            last,
            stamp,
            pinned,
            active,
        })
    }
}
impl Link {
    pub fn new(community: PublicKey, channel: &str, seller: PublicKey) -> Self {
        Self {
            community,
            channel: channel.into(),
            seller,
            last: EventId::from_byte_array([0; 32]),
            stamp: None,
            pinned: None,
            active: None,
        }
    }

    pub fn generation(&self) -> Option<EventId> {
        self.active
    }

    /// Produce the four-field stock Buzz bot row only for a current reader.
    pub fn bot_row(
        &self,
        reader: &Access<'_>,
        directory: &Directory<'_>,
        now: Timestamp,
    ) -> Option<[String; 4]> {
        self.resolve(reader, directory, now)?;
        Some([
            "p".into(),
            self.seller.to_hex(),
            String::new(),
            "bot".into(),
        ])
    }

    /// Resolve only for a current human reader. Handles are pinned byte-for-byte.
    /// A renamed seller is unavailable under the new handle until remove + add.
    /// Removal by key still works while renamed or offline.
    pub fn resolve<'a>(
        &self,
        reader: &Access<'_>,
        directory: &'a Directory<'_>,
        now: Timestamp,
    ) -> Option<(PublicKey, EventId, &'a str)> {
        if !self.in_scope(reader)
            || !reader.members.contains(&reader.actor)
            || reader.members.contains(&self.seller)
        {
            return None;
        }
        let name = directory.get(self.seller, now)?.0;
        if self.pinned.as_deref() != Some(name) {
            return None;
        }
        Some((self.seller, self.active?, name))
    }

    fn in_scope(&self, access: &Access<'_>) -> bool {
        access.community == self.community
            && access.channel == self.channel
            && valid_channel(&self.channel)
    }

    /// Return the replacement state to commit atomically with authorization.
    /// Preserve the last timestamp even on no-ops. Equal-time distinct commands
    /// are ambiguous without an ordering signal: reject rather than resurrect.
    pub fn apply(
        &self,
        access: &Access<'_>,
        command: &Event,
        directory: &Directory<'_>,
        now: Timestamp,
    ) -> Result<Self> {
        let add = match command.kind.as_u16() {
            ADD => true,
            REMOVE => false,
            _ => return Err(Error("not a picker command")),
        };
        let at = command.created_at.as_secs();
        if !self.in_scope(access)
            || !access.may_manage
            || access.actor != command.pubkey
            || !access.members.contains(&access.actor)
            || access.members.contains(&self.seller)
            || !command.content.is_empty()
            || command.tags.len() > 5
            || at < now.as_secs().saturating_sub(60)
            || at > now.as_secs().saturating_add(15)
            || command.verify().is_err()
        {
            return Err(Error("unauthorized picker command"));
        }
        let (mut channel, mut target, mut role, mut client) = (false, false, false, false);
        let mut ms = None;
        for tag in command.tags.iter() {
            match tag.as_slice() {
                [k, v] if k == "h" && !channel && v == &self.channel => channel = true,
                [k, v] if k == "p" && !target && v == &self.seller.to_hex() => target = true,
                [k, v] if k == "role" && add && !role && v == "member" => role = true,
                [k, v]
                    if k == "client-id"
                        && !client
                        && !v.is_empty()
                        && v.len() <= 128
                        && v.bytes().all(|b| b.is_ascii_graphic()) =>
                {
                    client = true
                }
                [k, v]
                    if k == "ms"
                        && ms.is_none()
                        && !v.is_empty()
                        && v.len() <= 3
                        && v.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    ms = Some(v.parse::<u16>().map_err(|_| Error("invalid picker time"))?)
                }
                _ => return Err(Error("unexpected picker tag")),
            }
        }
        if !channel || !target {
            return Err(Error("incomplete picker command"));
        }
        // ACK an exact retry without reactivating or projecting an offline key.
        if self.stamp.is_some() && self.last == command.id {
            return Ok(self.clone());
        }
        let stamp = (at, ms.unwrap_or(0));
        if self.stamp.is_some_and(|prev| stamp <= prev) {
            return Err(Error("stale command or unavailable expert"));
        }
        let active = if add {
            Some(self.active.unwrap_or(command.id))
        } else {
            None
        };
        Ok(Self {
            last: command.id,
            stamp: Some(stamp),
            pinned: if !add {
                None
            } else if self.active.is_some() {
                self.resolve(access, directory, now)
                    .ok_or(Error("inactive expert"))?;
                self.pinned.clone()
            } else {
                Some(
                    directory
                        .unique(self.seller, now)
                        .ok_or(Error("unavailable or ambiguous expert"))?
                        .0
                        .to_owned(),
                )
            },
            active,
            ..self.clone()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};
    const ROOM: &str = "00000000-0000-0000-0000-000000000001";
    fn sign(keys: &Keys, kind: u16, tags: &[&[&str]], text: &str, at: u64) -> Event {
        EventBuilder::new(Kind::from(kind), text)
            .allow_self_tagging()
            .tags(
                tags.iter()
                    .map(|row| Tag::parse(row.iter().copied()).unwrap()),
            )
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(keys)
            .unwrap()
    }
    fn listing(keys: &Keys, name: &str) -> (Event, Event) {
        (
            sign(
                keys,
                0,
                &[],
                &serde_json::json!({"name":name}).to_string(),
                1000,
            ),
            sign(
                keys,
                30340,
                &[
                    &["d", "maxplayer-seller"],
                    &["v", "1"],
                    &["t", "maxplayer"],
                    &["rate", "0"],
                    &["accepting", "y"],
                    &["takes_payment", "none"],
                    &["admits_targeted", "open"],
                    &["buzz-reply-v1", "y"],
                    &["accepted_mints", "https://mint.example"],
                    &["in_flight", "0"],
                    &["admits_pool", "closed"],
                ],
                "",
                1000,
            ),
        )
    }
    #[test]
    fn paired_discovery_never_falls_back_to_open() {
        let k = Keys::generate();
        let (p, open) = listing(&k, "calc-lab");
        let now = Timestamp::from(1001);
        let buyer = Keys::generate().public_key();
        let seller = k.public_key();
        let beat = |change: &str, v: &str| {
            let tags = open.tags.iter().map(|t| {
                let mut row = t.as_slice().to_vec();
                match row[0].as_str() {
                    key if key == change => row[1] = v.into(),
                    "admits_targeted" => row[1] = "named".into(),
                    "buzz-reply-v1" => row[1] = "paired".into(),
                    _ => {}
                }
                Tag::parse(row).unwrap()
            });
            EventBuilder::new(Kind::from(30340), "")
                .tags(tags)
                .custom_created_at(open.created_at)
                .sign_with_keys(&k)
                .unwrap()
        };
        let b = beat("", "");
        assert!(!available(&b, now));
        assert!(
            Directory::new([(&p, &b)], [], now)
                .search("", 1, now)
                .is_empty()
        );
        assert!(paired_available(&b, now, seller));
        assert!(!paired_available(&b, now, buyer));
        assert_eq!(
            Directory::paired([(&p, &b)], [], now, buyer, seller).search("calc", 1, now),
            vec![&p]
        );
        for bad in [
            beat("admits_pool", "open"),
            beat("admits_targeted", "open"),
            beat("rate", "1"),
            beat("accepting", "n"),
            open.clone(),
        ] {
            assert!(!paired_available(&bad, now, seller));
            assert!(
                Directory::paired([(&p, &bad)], [], now, buyer, seller)
                    .search("", 1, now)
                    .is_empty()
            );
        }
    }
    #[test]
    fn signed_prefix_search_collision_and_expiry() {
        let (p, b) = listing(&Keys::generate(), "calc-lab");
        let (other, same) = listing(&Keys::generate(), "CALC-LAB");
        let now = Timestamp::from(1001);
        let d = Directory::new([(&p, &b)], [], now);
        assert_eq!(d.search("CALC", 1, now), vec![&p]);
        assert!(d.search("", 50, Timestamp::from(1601)).is_empty());
        assert!(
            Directory::new([(&p, &b), (&other, &same)], [], now)
                .search("", 50, now)
                .is_empty()
        );
        assert!(
            Directory::new([(&p, &same)], [], now)
                .search("", 50, now)
                .is_empty()
        );
        assert!(
            Directory::new([(&p, &b)], ["Calc-Lab"], now)
                .search("", 50, now)
                .is_empty()
        );
        let mut forged = p.clone();
        forged.content = r#"{"name":"different"}"#.into();
        assert!(
            Directory::new([(&forged, &b)], [], now)
                .search("", 50, now)
                .is_empty()
        );
    }
    #[test]
    fn conflicting_same_second_heartbeats_cannot_select_a_winner() {
        let k = Keys::generate();
        let (p, b) = listing(&k, "calc-lab");
        let now = Timestamp::from(1001);
        let mut tags: Vec<_> = b.tags.iter().cloned().collect();
        tags.push(Tag::parse(["extra", "1"]).unwrap());
        let alt = EventBuilder::new(Kind::from(30340), "")
            .tags(tags)
            .custom_created_at(b.created_at)
            .sign_with_keys(&k)
            .unwrap();
        assert!(available(&alt, now));
        assert_ne!(alt.id, b.id);
        for pair in [[&b, &alt, &b], [&alt, &b, &b]] {
            assert!(
                Directory::new(pair.map(|beat| (&p, beat)), [], now)
                    .get(p.pubkey, now)
                    .is_none()
            );
        }
    }
    #[test]
    fn native_add_offline_remove_and_readd_never_change_membership() {
        let actor = Keys::generate();
        let seller = Keys::generate();
        let (p, b) = listing(&seller, "calc-lab");
        let now = Timestamp::from(1005);
        let d = Directory::new([(&p, &b)], [], now);
        let offline = Directory::new([], [], now);
        let members = BTreeSet::from([actor.public_key()]);
        let a = Access {
            community: Keys::generate().public_key(),
            channel: ROOM,
            actor: actor.public_key(),
            members: &members,
            may_manage: true,
        };
        let initial = Link::new(a.community, ROOM, p.pubkey);
        let key = p.pubkey.to_hex();
        let h = &["h", ROOM][..];
        let target = &["p", key.as_str()][..];
        let add = sign(&actor, ADD, &[h, target, &["role", "member"]], "", 1001);
        let remove = sign(&actor, REMOVE, &[h, target], "", 1002);
        assert!(initial.apply(&a, &add, &offline, now).is_err());
        let linked = initial.apply(&a, &add, &d, now).unwrap();
        let (other, beat) = listing(&Keys::generate(), "CALC-lab");
        let collision = Directory::new([(&p, &b), (&other, &beat)], [], now);
        assert!(initial.apply(&a, &add, &collision, now).is_err());
        assert!(linked.resolve(&a, &collision, now).is_some());
        assert_eq!(
            Directory::new([(&p, &b), (&p, &b)], [], now)
                .search("calc", 5, now)
                .len(),
            1
        );
        let bad_room = "00000000-0000-0000-0000-00000000000A";
        let bad = Link::new(a.community, bad_room, p.pubkey);
        let cmd = sign(&actor, ADD, &[&["h", bad_room], target], "", 1001);
        assert!(
            bad.apply(
                &Access {
                    channel: bad_room,
                    ..a
                },
                &cmd,
                &d,
                now
            )
            .is_err()
        );
        assert!(linked.apply(&a, &add, &d, now).unwrap() == linked);
        assert_eq!(linked.generation(), Some(add.id));
        assert_eq!(linked.bot_row(&a, &d, now).unwrap(), ["p", &key, "", "bot"]);
        assert!(
            linked
                .bot_row(
                    &Access {
                        actor: p.pubkey,
                        ..a
                    },
                    &d,
                    now
                )
                .is_none()
        );
        for (field, value) in [
            ("stamp", serde_json::json!(null)),
            ("stamp", serde_json::json!([1001, 1000])),
            ("active", serde_json::json!("00".repeat(32))),
            ("last", serde_json::json!("00".repeat(32))),
            ("pinned", serde_json::json!("@other")),
            ("channel", serde_json::json!("invalid")),
            ("active", serde_json::json!(null)),
            ("pinned", serde_json::json!(null)),
        ] {
            let mut data = serde_json::to_value(&linked).unwrap();
            data[field] = value;
            assert!(serde_json::from_value::<Link>(data).is_err(), "{field}");
        }
        let (profile, beat) = listing(&seller, "renamed");
        let renamed = Directory::new([(&profile, &beat)], [], now);
        assert!(linked.resolve(&a, &renamed, now).is_none());
        let readd = sign(&actor, ADD, &[h, target], "", 1003);
        assert!(linked.apply(&a, &readd, &renamed, now).is_err());
        let fresh = linked
            .apply(&a, &remove, &renamed, now)
            .unwrap()
            .apply(&a, &readd, &renamed, now)
            .unwrap();
        assert_eq!(fresh.resolve(&a, &renamed, now).unwrap().2, "renamed");
        let gone = linked.apply(&a, &remove, &offline, now).unwrap();
        assert!(gone.bot_row(&a, &d, now).is_none());
        let restored: Link = serde_json::from_slice(&serde_json::to_vec(&gone).unwrap()).unwrap();
        assert!(restored.apply(&a, &add, &d, now).is_err());
        let again = sign(
            &actor,
            ADD,
            &[h, target, &["ms", "003"], &["client-id", "mobile"]],
            "",
            1003,
        );
        let next = gone.apply(&a, &again, &d, now).unwrap();
        assert_eq!(next.generation(), Some(again.id));
        assert!(next.apply(&a, &remove, &d, now).is_err());
        assert_eq!(members, BTreeSet::from([actor.public_key()]));
    }
    #[test]
    fn reject_elevation_mixed_targets_and_wrong_authority() {
        let owner = Keys::generate();
        let (p, b) = listing(&Keys::generate(), "calc-lab");
        let now = Timestamp::from(1002);
        let d = Directory::new([(&p, &b)], [], now);
        let members = BTreeSet::from([owner.public_key()]);
        let a = Access {
            community: Keys::generate().public_key(),
            channel: ROOM,
            actor: owner.public_key(),
            members: &members,
            may_manage: true,
        };
        let l = Link::new(a.community, ROOM, p.pubkey);
        let h = &["h", ROOM][..];
        let key = p.pubkey.to_hex();
        let target = &["p", key.as_str()][..];
        let valid = sign(&owner, ADD, &[h, target], "", 1001);
        for bad in [
            sign(&owner, ADD, &[h, target, &["role", "admin"]], "", 1001),
            sign(
                &owner,
                ADD,
                &[h, target, &["p", &a.community.to_hex()]],
                "",
                1001,
            ),
            sign(&Keys::generate(), ADD, &[h, target], "", 1001),
            sign(&owner, ADD, &[h, target], "", 900),
            sign(&owner, ADD, &[h, target], "", 1100),
        ] {
            assert!(l.apply(&a, &bad, &d, now).is_err());
        }
        for bad in [
            Access {
                channel: "other",
                ..a
            },
            Access {
                may_manage: false,
                ..a
            },
            Access {
                community: p.pubkey,
                ..a
            },
        ] {
            assert!(l.apply(&bad, &valid, &d, now).is_err());
        }
    }
}
