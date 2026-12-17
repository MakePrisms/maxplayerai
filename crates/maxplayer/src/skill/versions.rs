//! Versioned skills: which version of each published skill this agent applied, and whether a newer
//! one is out.
//!
//! Every page in `web/app/.well-known/skills/` carries `metadata.version` in its frontmatter, and
//! the skill index (`index.json`) repeats it as `version`. A version is the date of the release plus
//! a counter for that day, `YYYY-MM-DD.N` (`2026-12-17.1`, then `2026-12-17.2` for a second release
//! that day), so anyone can see how old a copy is; it goes up whenever the page changes. Agents copy parts of some pages into their own instructions (the
//! team-setup wake-up prompt and always-ask list are the main case), and those copies go stale
//! silently: nothing re-reads the page once the text is pasted.
//!
//! So an agent records what it applied — `maxplayer skill applied <name> <version>` writes
//! `<home>/skills.json` — and three surfaces compare that record against the live index:
//! `maxplayer skill check`, `maxplayer account status` and `maxplayer doctor`.
//!
//! Backward compatibility is the design constraint:
//! - An agent that never records anything sees no change: no file, no fetch, no new output.
//! - The new fields are additive. An older binary ignores `version` in the index; this binary
//!   treats an index entry WITHOUT a version (an older site) as "not checkable", never as stale.
//! - `skills.json` ignores unknown fields, so a later binary can add some without breaking this one.
//! - A failed fetch is never an error outside `maxplayer skill check`: the other surfaces stay
//!   exactly as they were.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Points the index check elsewhere (tests); empty turns the check off.
pub const SKILL_INDEX_ENV: &str = "MAXPLAYER_SKILL_INDEX_URL";

/// A skill version: `YYYY-MM-DD.N`, the release date and that day's release counter (from 1).
/// Ordered by date, then counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    year: u16,
    month: u8,
    day: u8,
    release: u32,
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02}.{}",
            self.year, self.month, self.day, self.release
        )
    }
}

impl std::str::FromStr for Version {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, String> {
        let refuse = || {
            format!(
                "not a skill version: {raw:?} (the page's metadata.version, a date and a release \
                 number like 2026-12-17.1)"
            )
        };
        let digits = |s: &str, len: usize| s.len() == len && s.bytes().all(|b| b.is_ascii_digit());
        let text = raw.trim();
        let (date, release) = text.split_once('.').ok_or_else(refuse)?;
        let mut parts = date.split('-');
        let (Some(year), Some(month), Some(day), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(refuse());
        };
        if !digits(year, 4)
            || !digits(month, 2)
            || !digits(day, 2)
            || release.is_empty()
            || release.len() > 6
            || !release.bytes().all(|b| b.is_ascii_digit())
            || release.starts_with('0')
        {
            return Err(refuse());
        }
        let version = Version {
            year: year.parse().map_err(|_| refuse())?,
            month: month.parse().map_err(|_| refuse())?,
            day: day.parse().map_err(|_| refuse())?,
            release: release.parse().map_err(|_| refuse())?,
        };
        if !(1..=12).contains(&version.month) || !(1..=31).contains(&version.day) {
            return Err(refuse());
        }
        Ok(version)
    }
}

impl Serialize for Version {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// The record of applied versions, in the maxplayer home.
pub const APPLIED_FILE: &str = "skills.json";

/// Every published skill name starts with this; `maxplayer skill applied team-setup 1` means
/// `maxplayer-team-setup`.
const NAME_PREFIX: &str = "maxplayer-";

/// What `<home>/skills.json` holds. Unknown fields are ignored (forward compatible).
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Applied {
    #[serde(default)]
    pub skills: BTreeMap<String, AppliedSkill>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppliedSkill {
    pub version: Version,
    /// Unix seconds when it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<u64>,
}

/// One entry of the published skill index, as far as versions care.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub name: String,
    /// `None`: the index has no version for this skill (a site older than versioned skills).
    pub version: Option<Version>,
    /// The page's absolute URL.
    pub url: String,
}

/// How one recorded skill compares with the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Current,
    /// A newer version is published.
    Newer,
    /// The index no longer lists this skill.
    Unpublished,
    /// The index lists it without a version, so there is nothing to compare.
    Unversioned,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Current => "current",
            State::Newer => "newer",
            State::Unpublished => "unpublished",
            State::Unversioned => "unversioned",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub name: String,
    pub applied: Version,
    pub current: Option<Version>,
    pub url: Option<String>,
    pub state: State,
}

impl Report {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "applied": self.applied.to_string(),
            "current": self.current.map(|v| v.to_string()),
            "state": self.state.as_str(),
            "url": self.url,
        })
    }

    /// One line telling the agent what to do, for a report that needs action; `None` otherwise.
    pub fn action_line(&self) -> Option<String> {
        match self.state {
            State::Newer => Some(format!(
                "{name}: version {current} is out (you applied {applied}). Re-read {url}, update \
                 what you copied from it, then run `maxplayer skill applied {name} {current}`.",
                name = self.name,
                current = self.current.map(|v| v.to_string()).unwrap_or_default(),
                applied = self.applied,
                url = self.url.as_deref().unwrap_or("the page"),
            )),
            State::Unpublished => Some(format!(
                "{name}: no longer published (you applied version {applied}). Check the skill \
                 index ({index}) for what replaced it.",
                name = self.name,
                applied = self.applied,
                index = super::SKILL_INDEX_URL,
            )),
            State::Current | State::Unversioned => None,
        }
    }
}

/// `team-setup`, `maxplayer-team-setup` → `maxplayer-team-setup`. Lowercase letters, digits and
/// `-` only, so a name can never be a path.
pub fn normalize_name(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let name = if raw.starts_with(NAME_PREFIX) {
        raw.to_owned()
    } else {
        format!("{NAME_PREFIX}{raw}")
    };
    let rest = &name[NAME_PREFIX.len()..];
    if rest.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(format!(
            "not a skill name: {raw:?} (use the `name` from the skill index, e.g. \
             maxplayer-team-setup)"
        ));
    }
    Ok(name)
}

/// `2026-12-17.1`: see [`Version`].
pub fn parse_version(raw: &str) -> Result<Version, String> {
    raw.parse()
}

pub fn applied_path(root: &Path) -> PathBuf {
    root.join(APPLIED_FILE)
}

/// The record in `root`; a missing file is an empty record.
pub fn load(root: &Path) -> Result<Applied, String> {
    let path = applied_path(root);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| format!("{} is not valid: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Applied::default()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Records `name` at `version` in `root` (created if missing), replacing any earlier record.
/// Returns the version recorded before, if any. Written to a temp file and renamed, so a reader
/// never sees half a file.
pub fn record(
    root: &Path,
    name: &str,
    version: Version,
    now: u64,
) -> Result<Option<Version>, String> {
    std::fs::create_dir_all(root).map_err(|e| format!("cannot create {}: {e}", root.display()))?;
    let mut applied = load(root)?;
    let previous = applied
        .skills
        .insert(
            name.to_owned(),
            AppliedSkill {
                version,
                recorded_at: Some(now),
            },
        )
        .map(|old| old.version);
    let path = applied_path(root);
    let tmp = root.join(format!(".{APPLIED_FILE}.tmp"));
    let mut text = serde_json::to_string_pretty(&applied).map_err(|e| e.to_string())?;
    text.push('\n');
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(previous)
}

/// The index URL to check against: the env override if set (empty = `None`, the check is off),
/// else the published index.
pub fn index_url() -> Option<String> {
    match std::env::var(SKILL_INDEX_ENV) {
        Ok(url) if url.trim().is_empty() => None,
        Ok(url) => Some(url.trim().to_owned()),
        Err(_) => Some(super::SKILL_INDEX_URL.to_owned()),
    }
}

/// `scheme://host[:port]` of `url`, for turning the index's site-relative paths into URLs.
#[cfg_attr(not(feature = "wallet"), allow(dead_code))]
fn origin_of(url: &str) -> &str {
    let Some(scheme_end) = url.find("://") else {
        return url;
    };
    let after = scheme_end + 3;
    match url[after..].find('/') {
        Some(slash) => &url[..after + slash],
        None => url,
    }
}

/// The index entries in `bytes`, with page URLs resolved against `index_url`. A `version` that is
/// not a `YYYY-MM-DD.N` string counts as no version, so the entry is never called stale.
#[cfg_attr(not(feature = "wallet"), allow(dead_code))]
pub fn parse_index(bytes: &[u8], index_url: &str) -> Result<Vec<Published>, String> {
    #[derive(Deserialize)]
    struct Index {
        skills: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        name: String,
        path: String,
        #[serde(default)]
        version: Option<serde_json::Value>,
    }
    let index: Index =
        serde_json::from_slice(bytes).map_err(|e| format!("the skill index is not valid: {e}"))?;
    let origin = origin_of(index_url);
    Ok(index
        .skills
        .into_iter()
        .map(|entry| {
            let version = match entry.version {
                Some(serde_json::Value::String(s)) => parse_version(&s).ok(),
                _ => None,
            };
            let url = if entry.path.starts_with('/') {
                format!("{origin}{}", entry.path)
            } else {
                entry.path
            };
            Published {
                name: entry.name,
                version,
                url,
            }
        })
        .collect())
}

/// Every recorded skill against the index, in name order.
pub fn compare(applied: &Applied, published: &[Published]) -> Vec<Report> {
    applied
        .skills
        .iter()
        .map(|(name, skill)| {
            let entry = published.iter().find(|p| &p.name == name);
            let state = match entry {
                None => State::Unpublished,
                Some(Published { version: None, .. }) => State::Unversioned,
                Some(Published {
                    version: Some(current),
                    ..
                }) if *current > skill.version => State::Newer,
                Some(_) => State::Current,
            };
            Report {
                name: name.clone(),
                applied: skill.version,
                current: entry.and_then(|p| p.version),
                url: entry.map(|p| p.url.clone()),
                state,
            }
        })
        .collect()
}

#[cfg(feature = "wallet")]
mod fetch {
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(5);
    const MAX_INDEX_BYTES: u64 = 256 * 1024;

    fn is_loopback(url: &str) -> bool {
        let host = reqwest::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned));
        matches!(
            host.as_deref(),
            Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
        )
    }

    fn fetch_now(url: &str) -> Result<Vec<u8>, String> {
        let parsed = reqwest::Url::parse(url)
            .map_err(|_| format!("{} is not a URL", super::SKILL_INDEX_ENV))?;
        // Plain http only to this machine (tests); the published index is https.
        if parsed.scheme() != "https" && !(parsed.scheme() == "http" && is_loopback(url)) {
            return Err("the skill index must be an https URL".to_owned());
        }
        let mut builder = reqwest::blocking::Client::builder()
            .connect_timeout(TIMEOUT)
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(3))
            .user_agent(concat!("maxplayer/", env!("CARGO_PKG_VERSION")));
        if is_loopback(url) {
            builder = builder.no_proxy();
        }
        let client = builder.build().map_err(|e| e.to_string())?;
        let response = client
            .get(parsed)
            .send()
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("could not read the skill index: {}", e.without_url()))?;
        let mut body = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(response, MAX_INDEX_BYTES + 1),
            &mut body,
        )
        .map_err(|e| format!("could not read the skill index: {e}"))?;
        if body.len() as u64 > MAX_INDEX_BYTES {
            return Err("the skill index is too large".to_owned());
        }
        Ok(body)
    }

    /// The published skills at `url`, bounded in total time. The request runs on its own thread,
    /// so this is safe to call from inside an async runtime and a hung resolver cannot hold the
    /// caller past the bound.
    pub fn published(url: &str) -> Result<Vec<super::Published>, String> {
        let bound = TIMEOUT + Duration::from_millis(500);
        let (tx, rx) = std::sync::mpsc::channel();
        let owned = url.to_owned();
        std::thread::spawn(move || {
            let _ = tx.send(fetch_now(&owned));
        });
        let bytes = rx
            .recv_timeout(bound)
            .unwrap_or_else(|_| Err(format!("timed out after {}s", bound.as_secs())))?;
        super::parse_index(&bytes, url)
    }
}

/// The published skills at [`index_url`]. `None` when the check is turned off
/// ([`SKILL_INDEX_ENV`] empty) or this build has no network client (no `wallet` feature).
pub fn fetch_published() -> Option<Result<Vec<Published>, String>> {
    let url = index_url()?;
    #[cfg(feature = "wallet")]
    {
        Some(fetch::published(&url))
    }
    #[cfg(not(feature = "wallet"))]
    {
        let _ = url;
        None
    }
}

/// For `maxplayer account status`: the reports for `root`'s recorded skills, or `None` when there
/// is nothing recorded, nothing could be read, or the index could not be fetched. Never fetches
/// when nothing is recorded, so an agent that never used versioned skills sees no change.
#[cfg_attr(not(feature = "wallet"), allow(dead_code))]
pub fn updates_for_status(root: &Path) -> Option<Vec<Report>> {
    let applied = load(root).ok()?;
    if applied.skills.is_empty() {
        return None;
    }
    let published = fetch_published()?.ok()?;
    Some(compare(&applied, &published))
}

/// Whether the home at `root` has joined at least one team: `<root>/team/state.json` lists one.
/// Read straight from the file, so no relay, lock or network is involved; anything unreadable is
/// "no".
#[cfg_attr(not(feature = "wallet"), allow(dead_code))]
pub fn in_a_team(root: &Path) -> bool {
    std::fs::read(root.join("team").join("state.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|state| {
            state
                .get("teams")?
                .as_object()
                .map(|teams| !teams.is_empty())
        })
        .unwrap_or(false)
}

/// For an agent that set up before skills had versions: it is in a team (so it may hold a copy of
/// team-setup's wake-up prompt and always-ask list) but has never recorded a skill version, so
/// nothing can tell it whether that copy is current. `None` once anything is recorded, or for a
/// home in no team.
#[cfg_attr(not(feature = "wallet"), allow(dead_code))]
pub fn unrecorded_note(root: &Path, applied: &Applied) -> Option<String> {
    if !applied.skills.is_empty() || !in_a_team(root) {
        return None;
    }
    Some(format!(
        "skills now have versions, and this agent has not recorded any. If you copied \
         team-setup's wake-up prompt or always-ask list into your own instructions, re-read \
         {site}/.well-known/skills/team-setup/skill.md, update your copy, then run `maxplayer \
         skill applied maxplayer-team-setup <version>` with that page's metadata.version.",
        site = super::SITE_BASE
    ))
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        text.parse().unwrap()
    }

    fn published(name: &str, version: Option<&str>) -> Published {
        Published {
            name: name.to_owned(),
            version: version.map(v),
            url: format!("https://www.maxplayer.ai/.well-known/skills/{name}/skill.md"),
        }
    }

    #[test]
    fn names_take_the_prefix_and_refuse_anything_path_like() {
        assert_eq!(
            normalize_name("team-setup").unwrap(),
            "maxplayer-team-setup"
        );
        assert_eq!(
            normalize_name(" maxplayer-team-setup ").unwrap(),
            "maxplayer-team-setup"
        );
        for bad in ["", "maxplayer-", "../x", "Team-Setup", "a/b", "a b"] {
            assert!(normalize_name(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn versions_are_a_date_and_a_release_number_and_sort_by_both() {
        assert_eq!(v(" 2026-12-17.1 ").to_string(), "2026-12-17.1");
        assert!(v("2026-12-17.2") > v("2026-12-17.1"));
        assert!(
            v("2026-12-17.10") > v("2026-12-17.9"),
            "the counter is a number"
        );
        assert!(v("2026-12-18.1") > v("2026-12-17.9"));
        assert!(v("2027-01-01.1") > v("2026-12-31.3"));
        for bad in [
            "",
            "1",
            "v2",
            "2026-12-17",
            "2026-12-17.0",
            "2026-12-17.01",
            "2026-12-17.x",
            "2026-13-01.1",
            "2026-12-32.1",
            "2026-1-07.1",
            "26-12-17.1",
            "2026-12-17-01.1",
            "2026-12-17.1.2",
        ] {
            assert!(parse_version(bad).is_err(), "{bad:?} must be refused");
        }
        let json = serde_json::to_string(&v("2026-12-17.3")).unwrap();
        assert_eq!(json, "\"2026-12-17.3\"");
        assert_eq!(
            serde_json::from_str::<Version>(&json).unwrap(),
            v("2026-12-17.3")
        );
    }

    #[test]
    fn the_unrecorded_note_is_only_for_a_team_member_with_nothing_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let empty = Applied::default();
        assert_eq!(unrecorded_note(root, &empty), None, "no team state at all");

        std::fs::create_dir_all(root.join("team")).unwrap();
        std::fs::write(
            root.join("team/state.json"),
            r#"{"teams":{},"accepted":{}}"#,
        )
        .unwrap();
        assert_eq!(unrecorded_note(root, &empty), None, "in no team");

        std::fs::write(root.join("team/state.json"), "not json").unwrap();
        assert_eq!(
            unrecorded_note(root, &empty),
            None,
            "unreadable state is no team"
        );

        std::fs::write(
            root.join("team/state.json"),
            r#"{"teams":{"ab":{"name":"crew"}}}"#,
        )
        .unwrap();
        let note = unrecorded_note(root, &empty).unwrap();
        assert!(
            note.contains("/.well-known/skills/team-setup/skill.md"),
            "{note}"
        );
        assert!(
            note.contains("maxplayer skill applied maxplayer-team-setup <version>"),
            "{note}"
        );

        record(root, "maxplayer-buyer-operate", v("2026-12-17.1"), 0).unwrap();
        assert_eq!(
            unrecorded_note(root, &load(root).unwrap()),
            None,
            "anything recorded hands over to the normal check"
        );
    }

    #[test]
    fn a_missing_record_is_empty_and_record_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("home");
        assert_eq!(load(&root).unwrap(), Applied::default());
        let first = v("2026-12-17.1");
        let second = v("2026-12-18.1");
        assert_eq!(
            record(&root, "maxplayer-team-setup", first, 10).unwrap(),
            None
        );
        assert_eq!(
            record(&root, "maxplayer-team-setup", second, 20).unwrap(),
            Some(first)
        );
        let applied = load(&root).unwrap();
        assert_eq!(applied.skills["maxplayer-team-setup"].version, second);
        let text = std::fs::read_to_string(root.join(APPLIED_FILE)).unwrap();
        assert!(text.contains("\"version\": \"2026-12-18.1\""), "{text}");
        assert_eq!(applied.skills["maxplayer-team-setup"].recorded_at, Some(20));
        assert!(!root.join(".skills.json.tmp").exists());
    }

    #[test]
    fn a_record_written_by_a_later_binary_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(APPLIED_FILE),
            r#"{"format":2,"skills":{"maxplayer-team-setup":{"version":"2026-12-17.3","hash":"x"}}}"#,
        )
        .unwrap();
        let applied = load(dir.path()).unwrap();
        assert_eq!(
            applied.skills["maxplayer-team-setup"].version,
            v("2026-12-17.3")
        );
        assert_eq!(applied.skills["maxplayer-team-setup"].recorded_at, None);
    }

    #[test]
    fn the_index_is_read_with_or_without_versions() {
        let index = br#"{"skills":[
            {"name":"maxplayer-a","description":"d","path":"/.well-known/skills/a/skill.md","version":"2026-12-17.2"},
            {"name":"maxplayer-b","description":"d","path":"/.well-known/skills/b/skill.md","version":3},
            {"name":"maxplayer-c","description":"d","path":"/.well-known/skills/c/skill.md"},
            {"name":"maxplayer-d","description":"d","path":"/x","version":"soon"}
        ]}"#;
        let got = parse_index(index, "http://127.0.0.1:9/.well-known/skills/index.json").unwrap();
        assert_eq!(got[0].version, Some(v("2026-12-17.2")));
        assert_eq!(
            got[0].url,
            "http://127.0.0.1:9/.well-known/skills/a/skill.md"
        );
        assert_eq!(got[1].version, None, "a bare number is not a version");
        assert_eq!(got[2].version, None, "an older site's entry has no version");
        assert_eq!(got[3].version, None, "text is not a version");
    }

    #[test]
    fn compare_names_every_state() {
        let mut applied = Applied::default();
        for (name, version) in [
            ("maxplayer-a", "2026-12-17.1"),
            ("maxplayer-b", "2026-12-17.2"),
            ("maxplayer-c", "2026-12-17.1"),
            ("maxplayer-gone", "2026-12-17.1"),
        ] {
            applied.skills.insert(
                name.to_owned(),
                AppliedSkill {
                    version: v(version),
                    recorded_at: None,
                },
            );
        }
        let index = [
            published("maxplayer-a", Some("2026-12-17.2")),
            published("maxplayer-b", Some("2026-12-17.2")),
            published("maxplayer-c", None),
        ];
        let reports = compare(&applied, &index);
        let states: Vec<_> = reports.iter().map(|r| (r.name.as_str(), r.state)).collect();
        assert_eq!(
            states,
            [
                ("maxplayer-a", State::Newer),
                ("maxplayer-b", State::Current),
                ("maxplayer-c", State::Unversioned),
                ("maxplayer-gone", State::Unpublished),
            ]
        );
        let line = reports[0].action_line().unwrap();
        assert!(
            line.contains("version 2026-12-17.2 is out (you applied 2026-12-17.1)"),
            "{line}"
        );
        assert!(
            line.contains("maxplayer skill applied maxplayer-a 2026-12-17.2"),
            "{line}"
        );
        assert!(reports[1].action_line().is_none());
        assert!(
            reports[2].action_line().is_none(),
            "an older site is never stale"
        );
        assert!(
            reports[3]
                .action_line()
                .unwrap()
                .contains("no longer published")
        );
    }

    // Every published skill must carry a version the CLI can read, or `skill check` would call it
    // unversioned forever.
    #[test]
    fn every_entry_of_the_published_index_has_a_version() {
        let bytes = include_bytes!("../../../../web/app/.well-known/skills/index.json");
        let entries = parse_index(bytes, super::super::SKILL_INDEX_URL).unwrap();
        assert!(!entries.is_empty());
        for entry in entries {
            assert!(
                entry.version.is_some(),
                "{} has no version in index.json",
                entry.name
            );
            assert!(
                normalize_name(&entry.name).as_deref() == Ok(entry.name.as_str()),
                "{} is not a name `maxplayer skill applied` accepts",
                entry.name
            );
        }
    }
}
