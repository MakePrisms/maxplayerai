//! Versioned skills: which version of each skill page this agent applied, and whether this
//! maxplayer carries a newer one.
//!
//! Every page in `web/app/.well-known/skills/` carries `metadata.version` in its frontmatter, and
//! the skill index (`index.json`) repeats it as `version`. A version is the date of the release plus
//! a counter for that day, `YYYY-MM-DD.N` (`2026-12-17.1`, then `2026-12-17.2` for a second release
//! that day), so anyone can see how old a copy is; it goes up whenever the page changes. Agents copy parts of some pages into their own instructions (the
//! team-setup wake-up prompt and always-ask list are the main case), and those copies go stale
//! silently: nothing re-reads the page once the text is pasted.
//!
//! So an agent records what it applied — `maxplayer skill applied <name> <version>` writes
//! `<home>/skills.json` — and three surfaces compare that record with the pages compiled into this
//! binary ([`super::pages`]): `maxplayer skill check`, `maxplayer account status` and `maxplayer
//! doctor`. Nothing is fetched, so the notice comes after an update of maxplayer, which is when the
//! new text applies.
//!
//! Backward compatibility is the design constraint:
//! - An agent that never records anything sees no change: no file, no new output.
//! - `skills.json` ignores unknown fields, so a later binary can add some without breaking this one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::pages::Page;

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
pub const NAME_PREFIX: &str = "maxplayer-";

/// Names the orientation page can be recorded under besides its own: what it was called until
/// 2026-12-18, and its folder with the prefix, which `maxplayer skill applied default` recorded
/// before the binary carried the pages.
const OVERVIEW_NAME: &str = "maxplayer-overview";
const OLD_OVERVIEW_NAMES: [&str; 2] = ["maxplayer-marketplace", "maxplayer-default"];

/// Today's name of the page `name` stands for; any other name is returned as it is.
pub fn current_name(name: &str) -> &str {
    if OLD_OVERVIEW_NAMES.contains(&name) {
        OVERVIEW_NAME
    } else {
        name
    }
}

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

/// How one recorded skill compares with this binary's pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Current,
    /// This binary carries a newer version.
    Newer,
    /// This binary has no such page.
    Unpublished,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Current => "current",
            State::Newer => "newer",
            State::Unpublished => "unpublished",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report<'a> {
    pub name: String,
    pub applied: Version,
    /// This binary's page of that name.
    pub page: Option<&'a Page>,
    pub state: State,
}

impl Report<'_> {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "applied": self.applied.to_string(),
            "current": self.page.map(|page| page.version.to_string()),
            "state": self.state.as_str(),
            "url": self.page.map(Page::url),
        })
    }

    /// One line telling the agent what to do, for a report that needs action; `None` otherwise.
    pub fn action_line(&self) -> Option<String> {
        let (name, applied) = (&self.name, self.applied);
        match (self.state, self.page) {
            (State::Newer, Some(page)) => Some(format!(
                "{name}: version {current} is in this maxplayer (you applied {applied}). Run \
                 `maxplayer skill show {short}`, update what you copied from it, then run \
                 `maxplayer skill applied {name} {current}`.",
                current = page.version,
                short = page.short_name(),
            )),
            (State::Unpublished, _) => Some(format!(
                "{name}: not in the docs of maxplayer {this} (you applied version {applied}): the \
                 page was removed, or it is newer than this maxplayer. `maxplayer skill` lists the \
                 pages it has.",
                this = maxplayer_core::version(),
            )),
            _ => None,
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

/// The record in `root`; a missing file is an empty record. A page recorded under an old name is
/// listed under today's, at the newest version recorded for it.
pub fn load(root: &Path) -> Result<Applied, String> {
    let path = applied_path(root);
    let mut applied: Applied = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| format!("{} is not valid: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Applied::default()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    for old_name in OLD_OVERVIEW_NAMES {
        if let Some(old) = applied.skills.remove(old_name) {
            let kept = applied
                .skills
                .entry(OVERVIEW_NAME.to_owned())
                .or_insert_with(|| old.clone());
            if old.version > kept.version {
                *kept = old;
            }
        }
    }
    Ok(applied)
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

/// Every recorded skill against `pages`, in name order. A recorded version higher than the page's
/// is current: it was copied from the website while this maxplayer was older.
pub fn compare<'a>(applied: &Applied, pages: &'a [Page]) -> Vec<Report<'a>> {
    applied
        .skills
        .iter()
        .map(|(name, skill)| {
            let page = pages.iter().find(|page| &page.name == name);
            let state = match page {
                None => State::Unpublished,
                Some(page) if page.version > skill.version => State::Newer,
                Some(_) => State::Current,
            };
            Report {
                name: name.clone(),
                applied: skill.version,
                page,
                state,
            }
        })
        .collect()
}

/// For `maxplayer account status`: the reports for `root`'s recorded skills, or `None` when nothing
/// is recorded or the record cannot be read.
#[cfg_attr(not(feature = "wallet"), allow(dead_code))]
pub fn updates_for_status(root: &Path) -> Option<Vec<Report<'static>>> {
    let applied = load(root).ok()?;
    if applied.skills.is_empty() {
        return None;
    }
    Some(compare(&applied, super::pages::all()))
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
         team-setup's wake-up prompt or always-ask list into your own instructions, run {show}, \
         update your copy, then run `maxplayer skill applied maxplayer-team-setup <version>` with \
         that page's metadata.version.",
        show = super::show_command("team-setup")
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

    fn page(dir: &str, version: &str) -> Page {
        Page {
            dir: dir.to_owned(),
            name: format!("maxplayer-{dir}"),
            description: String::new(),
            version: v(version),
            text: "",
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
    fn a_page_recorded_under_an_old_name_is_listed_and_kept_under_todays() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (record_text, version) in [
            (
                r#"{"maxplayer-marketplace":{"version":"2026-12-17.1"}}"#,
                "2026-12-17.1",
            ),
            (
                r#"{"maxplayer-default":{"version":"2026-12-20.1"}}"#,
                "2026-12-20.1",
            ),
            (
                r#"{"maxplayer-default":{"version":"2026-12-20.1"},
                    "maxplayer-marketplace":{"version":"2026-12-17.1"},
                    "maxplayer-overview":{"version":"2026-12-19.1"}}"#,
                "2026-12-20.1",
            ),
        ] {
            let text = format!(r#"{{"skills":{record_text}}}"#);
            std::fs::write(applied_path(root), text).unwrap();
            let applied = load(root).unwrap();
            assert_eq!(
                applied.skills.keys().collect::<Vec<_>>(),
                ["maxplayer-overview"]
            );
            assert_eq!(applied.skills["maxplayer-overview"].version, v(version));
            let reports = compare(&applied, crate::skill::pages::all());
            assert_eq!(reports[0].state, State::Newer, "{record_text}");
        }

        // Recording the page leaves only today's name in the file.
        let previous = record(root, "maxplayer-overview", v("2026-12-29.1"), 5).unwrap();
        assert_eq!(previous, Some(v("2026-12-20.1")));
        let text = std::fs::read_to_string(applied_path(root)).unwrap();
        assert!(text.contains("maxplayer-overview"), "{text}");
        assert!(
            !text.contains("marketplace") && !text.contains("default"),
            "{text}"
        );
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
            note.contains("run `maxplayer skill show team-setup`"),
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
    fn compare_names_every_state() {
        let mut applied = Applied::default();
        for (name, version) in [
            ("maxplayer-a", "2026-12-17.1"),
            ("maxplayer-b", "2026-12-17.2"),
            ("maxplayer-c", "2026-12-18.1"),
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
        let pages = [
            page("a", "2026-12-17.2"),
            page("b", "2026-12-17.2"),
            page("c", "2026-12-17.2"),
        ];
        let reports = compare(&applied, &pages);
        let states: Vec<_> = reports.iter().map(|r| (r.name.as_str(), r.state)).collect();
        assert_eq!(
            states,
            [
                ("maxplayer-a", State::Newer),
                ("maxplayer-b", State::Current),
                ("maxplayer-c", State::Current),
                ("maxplayer-gone", State::Unpublished),
            ],
            "a copy newer than this maxplayer (c) is not stale"
        );
        assert_eq!(
            reports[0].action_line().unwrap(),
            "maxplayer-a: version 2026-12-17.2 is in this maxplayer (you applied 2026-12-17.1). \
             Run `maxplayer skill show a`, update what you copied from it, then run `maxplayer \
             skill applied maxplayer-a 2026-12-17.2`."
        );
        assert!(reports[1].action_line().is_none());
        assert!(reports[2].action_line().is_none());
        let gone = reports[3].action_line().unwrap();
        assert!(
            gone.contains(&format!(
                "not in the docs of maxplayer {}",
                maxplayer_core::version()
            )) && gone.contains("removed, or it is newer than this maxplayer"),
            "{gone}"
        );
        assert_eq!(
            reports[3].to_json(),
            serde_json::json!({
                "name": "maxplayer-gone",
                "applied": "2026-12-17.1",
                "current": null,
                "state": "unpublished",
                "url": null,
            })
        );
    }

    #[test]
    fn every_page_has_a_name_that_skill_applied_accepts() {
        for page in super::super::pages::all() {
            assert_eq!(normalize_name(&page.name).as_ref(), Ok(&page.name));
        }
    }
}
