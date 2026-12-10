//! Shared web rules (docs/specs/web-team-chat.md §7.1) for the chat page: message text limits and
//! how a team list, team names, member lists and profile names are read from relay events. The page
//! (web/account) re-implements these in TypeScript; both sides read the same committed cases under
//! `testdata/web-rules/`, so a rule changed on one side fails here or in
//! `web/account/test/web-rules.test.ts` until the file and the other side match. CI never
//! regenerates the files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use maxplayer_team::{member_list, profile_names, removed_channels, team_name, validate_text, INVITE_PUBKEY};
use nostr_sdk::prelude::{Event, EventBuilder, JsonUtil, Keys, Kind, SecretKey, Tag, Timestamp};
use serde_json::{json, Value};

fn path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/web-rules")
        .join(name)
}

fn load(name: &str) -> Value {
    let p = path(name);
    let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", p.display()))
}

fn write(name: &str, value: &Value) {
    let text = serde_json::to_string_pretty(value).expect("json") + "\n";
    std::fs::write(path(name), text).unwrap_or_else(|e| panic!("write {name}: {e}"));
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_else(|| panic!("{key} missing in {v}"))
}

// ---------------------------------------------------------------- text.json

/// A case's text: `text`, or `unit` repeated `count` times (keeps 8000-character cases readable).
fn case_text(case: &Value) -> String {
    match case["text"].as_str() {
        Some(t) => t.to_owned(),
        None => s(case, "unit").repeat(case["count"].as_u64().expect("count") as usize),
    }
}

fn text_cases() -> Vec<Value> {
    let t = |why: &str, text: &str| json!({ "why": why, "text": text });
    let r = |why: &str, unit: &str, count: u64| json!({ "why": why, "unit": unit, "count": count });
    vec![
        t("empty text is refused", ""),
        t("one character", "a"),
        t("whitespace only is still text", " "),
        t("a newline only is still text", "\n"),
        r("8000 ASCII characters is the limit", "a", 8000),
        r("8001 ASCII characters is one too many", "a", 8001),
        r("8000 emoji are 8000 characters (16000 UTF-16 units): accepted", "\u{1F600}", 8000),
        r("8001 emoji are refused", "\u{1F600}", 8001),
        r("4000 two-unit characters plus 4000 ASCII: 8000 characters", "\u{1F600}a", 4000),
        r("a combining mark counts as its own character", "e\u{301}", 4001),
        r("8000 CJK characters (one UTF-16 unit, three UTF-8 bytes each)", "\u{4E2D}", 8000),
    ]
}

#[test]
fn text_cases_match_the_cli_rule() {
    let file = load("text.json");
    let cases = file["cases"].as_array().expect("cases");
    assert!(cases.len() >= 8, "text.json lost its cases");
    for case in cases {
        let ok = case["ok"].as_bool().expect("ok");
        assert_eq!(validate_text(&case_text(case)).is_ok(), ok, "text.json: {}", s(case, "why"));
    }
}

// ---------------------------------------------------------------- team.json

const T: u64 = 1_796_900_000;

/// Channel ids: UUIDs, as the relay makes them.
fn ch(n: char) -> String {
    format!("{n}{n}{n}{n}{n}{n}{n}{n}-0000-4000-8000-000000000000")
}

fn keys(hex_byte: &str) -> Keys {
    Keys::new(SecretKey::from_hex(&hex_byte.repeat(32)).expect("secret key"))
}

fn ev(k: &Keys, kind: u16, at: u64, content: &str, tags: Vec<Vec<String>>) -> Event {
    let tags: Vec<Tag> = tags.into_iter().map(|t| Tag::parse(t).expect("tag")).collect();
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags)
        .custom_created_at(Timestamp::from(at))
        .allow_self_tagging()
        .sign_with_keys(k)
        .expect("sign")
}

fn tag(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| (*p).to_owned()).collect()
}

/// The fixed scenario: who signs what, and why each team is or is not listed.
fn team_events() -> (Value, Vec<Event>) {
    let relay = keys("01");
    let me = keys("02");
    let alice = keys("03");
    let bob = keys("04");
    let mallory = keys("05");
    let (mh, ah) = (me.public_key().to_hex(), alice.public_key().to_hex());
    let rl = "wss://relay.example";
    let meta = |c: &str, name: &str, private: bool| {
        let mut tags = vec![tag(&["d", c]), tag(&["name", name])];
        if private {
            tags.push(tag(&["private"]));
            tags.push(tag(&["closed"]));
        }
        tags
    };
    let members = |c: &str, list: &[(&str, &str)]| {
        let mut tags = vec![tag(&["d", c])];
        for (pk, role) in list {
            tags.push(tag(&["p", pk, rl, role]));
        }
        tags
    };
    let (a, b, c, d, e, f) = (ch('a'), ch('b'), ch('c'), ch('d'), ch('e'), ch('f'));
    let (g, h, i, j) = (ch('1'), ch('2'), ch('3'), ch('4'));
    let mut events = vec![
        // Profiles.
        ev(&me, 0, T, r#"{"name":"Ada"}"#, vec![]),
        ev(&alice, 0, T, r#"{"name":"Old Alice"}"#, vec![]),
        ev(&alice, 0, T + 10, r#"{"display_name":"Alice B"}"#, vec![]),
        ev(&bob, 0, T, r#"{"name":"<script>alert(1)</script>"}"#, vec![]),
        ev(&mallory, 0, T + 5, r#"{"name":"Mallory"}"#, vec![]),
        ev(&mallory, 0, T + 6, r#"{"about":"a newest profile with no name clears the old one"}"#, vec![]),
        // A: added by the relay; the newest 39002 lists me (an older one did not).
        ev(&relay, 9000, T + 1, "", vec![tag(&["h", &a]), tag(&["p", &mh])]),
        ev(&relay, 39000, T + 1, "", meta(&a, "Ops Team", true)),
        ev(&relay, 39002, T + 1, "", members(&a, &[(&ah, "owner")])),
        ev(&relay, 39002, T + 2, "", members(&a, &[(&ah, "owner"), (&mh, "member"), (&mh, "admin")])),
        // B: created by me (a 9007, no 9000).
        ev(&me, 9007, T + 3, "", vec![tag(&["h", &b]), tag(&["name", "Builders"])]),
        ev(&relay, 39000, T + 3, "", meta(&b, "Builders", true)),
        ev(&relay, 39002, T + 3, "", members(&b, &[(&mh, "owner")])),
        // C: I left by 9022; the relay's list no longer has me.
        ev(&relay, 9000, T + 4, "", vec![tag(&["h", &c]), tag(&["p", &mh])]),
        ev(&relay, 39000, T + 4, "", meta(&c, "Left Team", true)),
        ev(&me, 9022, T + 20, "", vec![tag(&["h", &c])]),
        ev(&relay, 39002, T + 20, "", members(&c, &[(&ah, "owner")])),
        // D: a newer 9001 removes me, but the relay's 39002 still lists me: listed.
        ev(&relay, 9000, T + 4, "", vec![tag(&["h", &d]), tag(&["p", &mh])]),
        ev(&relay, 9001, T + 8, "", vec![tag(&["h", &d]), tag(&["p", &mh])]),
        ev(&relay, 39000, T + 4, "", meta(&d, "Still In", true)),
        ev(&relay, 39002, T + 4, "", members(&d, &[(&mh, "weird role!")])),
        // E: a newer 9000 adds me, but the relay's 39002 does not list me: not listed.
        ev(&relay, 9000, T + 30, "", vec![tag(&["h", &e]), tag(&["p", &mh])]),
        ev(&relay, 39000, T + 4, "", meta(&e, "Not Yet", true)),
        ev(&relay, 39002, T + 4, "", members(&e, &[(&ah, "owner")])),
        // F: 39000 and 39002 signed by someone other than the relay: not listed.
        ev(&relay, 9000, T + 4, "", vec![tag(&["h", &f]), tag(&["p", &mh])]),
        ev(&mallory, 39000, T + 4, "", meta(&f, "Forged", true)),
        ev(&mallory, 39002, T + 4, "", members(&f, &[(&mh, "member")])),
        // G (1111…): not a private channel: not listed.
        ev(&relay, 9000, T + 4, "", vec![tag(&["h", &g]), tag(&["p", &mh])]),
        ev(&relay, 39000, T + 4, "", meta(&g, "Public", false)),
        ev(&relay, 39002, T + 4, "", members(&g, &[(&mh, "member")])),
        // H (2222…): deleted: no 39000 any more, and the relay's removal notice names me.
        ev(&relay, 9000, T + 4, "", vec![tag(&["h", &h]), tag(&["p", &mh])]),
        ev(&relay, 39002, T + 4, "", members(&h, &[(&mh, "member")])),
        ev(&relay, 44101, T + 40, "", vec![tag(&["h", &h]), tag(&["p", &mh])]),
        // I (3333…): the team's name fails the label rule: listed, without a name.
        ev(&relay, 9000, T + 4, "", vec![tag(&["h", &i]), tag(&["p", &mh])]),
        ev(&relay, 39000, T + 4, "", meta(&i, "\u{1F4A5} boom", true)),
        ev(&relay, 39002, T + 4, "", members(&i, &[(&mh, "member"), (&ah, "member")])),
        // J (4444…): a 9000 from a non-relay key makes a candidate, nothing else: not listed.
        ev(&mallory, 9000, T + 4, "", vec![tag(&["h", &j]), tag(&["p", &mh])]),
        // Notices: an add in the same second as a removal keeps A; a forged removal of B is ignored.
        ev(&relay, 44101, T + 50, "", vec![tag(&["h", &a]), tag(&["p", &mh])]),
        ev(&relay, 44100, T + 50, "", vec![tag(&["h", &a]), tag(&["p", &mh])]),
        ev(&mallory, 44101, T + 60, "", vec![tag(&["h", &b]), tag(&["p", &mh])]),
    ];
    // Same created_at, two 39000s for B: the lower id wins (NIP-01), whichever it is.
    events.push(ev(&relay, 39000, T + 70, "", meta(&b, "Builders Two", true)));
    events.push(ev(&relay, 39000, T + 70, "", meta(&b, "Builders Three", true)));
    let keys = json!({
        "relay": relay.public_key().to_hex(),
        "me": mh,
        "alice": ah,
        "bob": bob.public_key().to_hex(),
        "mallory": mallory.public_key().to_hex(),
    });
    (keys, events)
}

fn tag_value<'a>(e: &'a Event, name: &str) -> Option<&'a str> {
    e.tags
        .iter()
        .find(|t| t.as_slice().first().map(String::as_str) == Some(name))
        .and_then(|t| t.as_slice().get(1).map(String::as_str))
}

fn newer(a: &Event, b: &Event) -> bool {
    (a.created_at, std::cmp::Reverse(a.id.to_hex())) > (b.created_at, std::cmp::Reverse(b.id.to_hex()))
}

/// The page's team list (spec §5.2), composed from the CLI's rules: candidates from 9000/9001
/// naming me and my own 9007/9022; listed only when the relay's newest 39000 is private and its
/// newest 39002 lists me. Sorted by channel here; the page orders by newest message.
fn team_list(events: &[Event], relay: &str, me: &str) -> Vec<Value> {
    let mut candidates = BTreeSet::new();
    for e in events {
        let names_me = e.tags.iter().any(|t| {
            t.as_slice().first().map(String::as_str) == Some("p") && t.as_slice().get(1).map(String::as_str) == Some(me)
        });
        let candidate = match e.kind.as_u16() {
            9000 | 9001 => names_me,
            9007 | 9022 => e.pubkey.to_hex() == me,
            _ => false,
        };
        if let (true, Some(h)) = (candidate, tag_value(e, "h")) {
            candidates.insert(h.to_owned());
        }
    }
    candidates
        .into_iter()
        .filter_map(|c| {
            let name = team_name(events, relay, &c)?;
            let meta = events
                .iter()
                .filter(|e| {
                    e.kind.as_u16() == 39000
                        && e.pubkey.to_hex() == relay
                        && e.tags.identifier() == Some(c.as_str())
                        && e.verify().is_ok()
                })
                .fold(None::<&Event>, |best, e| match best {
                    Some(b) if !newer(e, b) => Some(b),
                    _ => Some(e),
                })?;
            if !meta.tags.iter().any(|t| t.as_slice() == ["private"]) {
                return None;
            }
            let listed = member_list(events, relay, &c)?.iter().any(|(pk, _)| pk == me);
            listed.then(|| json!({ "channel": c, "name": name }))
        })
        .collect()
}

fn team_expected(events: &[Event], relay: &str, me: &str) -> Value {
    let mut channels = BTreeSet::new();
    for e in events {
        for t in ["h", "d"] {
            if let Some(v) = tag_value(e, t) {
                channels.insert(v.to_owned());
            }
        }
    }
    let mut names = BTreeMap::new();
    let mut lists = BTreeMap::new();
    for c in &channels {
        if let Some(n) = team_name(events, relay, c) {
            names.insert(c.clone(), json!(n));
        }
        if let Some(l) = member_list(events, relay, c) {
            lists.insert(c.clone(), json!(l));
        }
    }
    json!({
        "profile_names": profile_names(events),
        "team_names": names,
        "member_lists": lists,
        "removed_channels": removed_channels(events, relay, me),
        "teams": team_list(events, relay, me),
    })
}

#[test]
fn team_cases_match_the_cli_rules() {
    let file = load("team.json");
    assert_eq!(s(&file, "invite_pubkey"), INVITE_PUBKEY, "team.json: the invite key the page drops");
    let events: Vec<Event> = file["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|v| Event::from_json(v.to_string()).expect("event"))
        .collect();
    assert!(events.len() >= 30, "team.json lost its events");
    let keys = &file["keys"];
    let got = team_expected(&events, s(keys, "relay"), s(keys, "me"));
    assert_eq!(got, file["expected"], "team.json: the CLI's rules disagree with the committed answers");
    // The scenario still covers what the page's tests rely on.
    let teams = got["teams"].as_array().expect("teams");
    assert_eq!(teams.len(), 4, "A, B, D and I (3333…) are listed: {teams:?}");
}

/// `cargo test -p maxplayer-team --test web_rules -- --ignored regenerate_web_rules` after a
/// deliberate rule change; commit the result, then update the page until web/account's tests pass.
#[test]
#[ignore = "rewrites testdata/web-rules/text.json and team.json"]
fn regenerate_web_rules() {
    let cases: Vec<Value> = text_cases()
        .into_iter()
        .map(|mut c| {
            c["ok"] = json!(validate_text(&case_text(&c)).is_ok());
            c
        })
        .collect();
    write(
        "text.json",
        &json!({
            "about": "Team message text (spec web-team-chat.md §7.1): text, or unit repeated count times -> accepted (ok) under maxplayer-team validate_text, 1-8000 characters counted as Unicode scalar values (a JS page counts [...text].length, not .length). Regenerate with cargo test -p maxplayer-team --test web_rules -- --ignored regenerate_web_rules.",
            "cases": cases,
        }),
    );
    let (keys, events) = team_events();
    let relay = keys["relay"].as_str().expect("relay").to_owned();
    let me = keys["me"].as_str().expect("me").to_owned();
    let expected = team_expected(&events, &relay, &me);
    let events: Vec<Value> = events.iter().map(|e| serde_json::from_str(&e.as_json()).expect("event")).collect();
    write(
        "team.json",
        &json!({
            "about": "Team list, team names, member lists, profile names and removal notices (spec web-team-chat.md §5.2, §7.1): signed events (some by a non-relay key) plus the relay key and me -> what maxplayer-team's profile_names, team_name, member_list and removed_channels return, and the page's team list (sorted by channel). Secret keys are 32 bytes of 01 (relay), 02 (me), 03 (alice), 04 (bob), 05 (mallory). Regenerate with cargo test -p maxplayer-team --test web_rules -- --ignored regenerate_web_rules.",
            "invite_pubkey": INVITE_PUBKEY,
            "keys": keys,
            "events": events,
            "expected": expected,
        }),
    );
}
