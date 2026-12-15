//! Shared web rules (docs/specs/web-team-chat.md §7.1) for the chat page: message text limits, how a
//! team list, team names, member lists and profile names are read from relay events, and the
//! attachment rules (docs/specs/web-chat-attachments.md §8: `imeta`, the upload classifier,
//! file names, the Blossom kind 24242 and the team setting read from a 39000). The page
//! (web/account) re-implements these in TypeScript; both sides read the same committed cases under
//! `testdata/web-rules/`, so a rule changed on one side fails here or in
//! `web/account/test/web-rules.test.ts` until the file and the other side match. CI never
//! regenerates the files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use maxplayer_core::team_attachments::{self as ta, Sniff};
use maxplayer_team::{
    member_list, profile_names, removed_channels, team_attachments, team_name, validate_text, INVITE_PUBKEY,
};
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

// ---------------------------------------------------------------- attachments.json

const ATT_RELAY: &str = "wss://relay.example";
const X1: &str = "3700349e2b1b4d8e1c2a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
const X2: &str = "9a2f1e0d3c4b5a69788796a5b4c3d2e1f00112233445566778899aabbccddeef";

/// One `imeta` case: the fields after "imeta", and the relay the reader is on.
fn imeta_cases() -> Vec<Value> {
    let c = |why: &str, fields: Vec<String>| json!({ "why": why, "relay": ATT_RELAY, "fields": fields });
    let on = |why: &str, relay: &str, fields: Vec<String>| json!({ "why": why, "relay": relay, "fields": fields });
    let f = |parts: &[&str]| parts.iter().map(|p| (*p).to_owned()).collect::<Vec<String>>();
    let url = format!("url https://relay.example/media/{X1}.png");
    let rel = format!("url /media/{X1}.png");
    let x = format!("x {X1}");
    vec![
        c("every field, absolute URL on this relay, local thumb kept", f(&[&url, "m image/png", &x, "size 12", "dim 640x480", "blurhash LKO2?U%2Tw=w]~RBVZRi};RPxuwH", &format!("thumb https://relay.example/media/{X1}.thumb.webp"), "filename cat.png"])),
        c("a relative /media/ URL is this relay's", f(&[&rel, "m image/png", &x, "size 12"])),
        c("a URL on another host is never fetched", f(&[&format!("url https://evil.example/media/{X1}.png"), "m image/png", &x, "size 12"])),
        c("http:// is not this wss:// relay's media origin", f(&[&format!("url http://relay.example/media/{X1}.png"), "m image/png", &x, "size 12"])),
        c("a host in another case is not this relay", f(&[&format!("url https://Relay.example/media/{X1}.png"), "m image/png", &x, "size 12"])),
        c("a query string", f(&[&format!("url /media/{X1}.png?a=1"), "m image/png", &x, "size 12"])),
        c("a fragment", f(&[&format!("url /media/{X1}.png#a"), "m image/png", &x, "size 12"])),
        c("percent-encoding", f(&[&format!("url /media/{X1}%2epng"), "m image/png", &x, "size 12"])),
        c("a deeper path", f(&[&format!("url /media/{X1}.png/x"), "m image/png", &x, "size 12"])),
        c("no extension", f(&[&format!("url /media/{X1}"), "m image/png", &x, "size 12"])),
        c("an uppercase extension", f(&[&format!("url /media/{X1}.PNG"), "m image/png", &x, "size 12"])),
        c("a nine-character extension", f(&[&format!("url /media/{X1}.abcdefghi"), "m image/png", &x, "size 12"])),
        c("an eight-character extension", f(&[&format!("url /media/{X1}.abcdefgh"), "m application/octet-stream", &x, "size 12"])),
        c("the thumbnail URL is not the file's URL", f(&[&format!("url /media/{X1}.thumb.png"), "m image/png", &x, "size 12"])),
        c("the URL names another hash than x", f(&[&format!("url /media/{X2}.png"), "m image/png", &x, "size 12"])),
        c("two x fields", f(&[&rel, "m image/png", &x, &x, "size 12"])),
        c("two url fields", f(&[&rel, &rel, "m image/png", &x, "size 12"])),
        c("two size fields", f(&[&rel, "m image/png", &x, "size 12", "size 13"])),
        c("two m fields", f(&[&rel, "m image/png", "m image/gif", &x, "size 12"])),
        c("no x", f(&[&rel, "m image/png", "size 12"])),
        c("no size", f(&[&rel, "m image/png", &x])),
        c("no m", f(&[&rel, &x, "size 12"])),
        c("an empty m", f(&[&rel, "m ", &x, "size 12"])),
        c("x in uppercase hex", f(&[&format!("url /media/{}.png", X1.to_uppercase()), "m image/png", &format!("x {}", X1.to_uppercase()), "size 12"])),
        c("x of 63 characters", f(&[&format!("url /media/{}.png", &X1[..63]), "m image/png", &format!("x {}", &X1[..63]), "size 12"])),
        c("a size that is not a number", f(&[&rel, "m image/png", &x, "size 12a"])),
        c("a negative size", f(&[&rel, "m image/png", &x, "size -1"])),
        c("a size with a plus sign parses (Rust u64)", f(&[&rel, "m image/png", &x, "size +12"])),
        c("a size with leading zeros parses", f(&[&rel, "m image/png", &x, "size 0012"])),
        c("a size past u64", f(&[&rel, "m image/png", &x, "size 18446744073709551616"])),
        c("an empty size", f(&[&rel, "m image/png", &x, "size "])),
        c("a thumb with another hash is dropped, the file kept", f(&[&rel, "m image/png", &x, "size 12", &format!("thumb /media/{X2}.thumb.jpg")])),
        c("a thumb on another host is dropped", f(&[&rel, "m video/mp4", &x, "size 12", &format!("thumb https://evil.example/media/{X1}.thumb.jpg")])),
        c("a relative local thumb is kept", f(&[&format!("url /media/{X1}.mp4"), "m video/mp4", &x, "size 1048576", &format!("thumb /media/{X1}.thumb.jpg"), "duration 3.5"])),
        c("a thumb that is the file itself is dropped", f(&[&rel, "m image/png", &x, "size 12", &format!("thumb /media/{X1}.png")])),
        c("the last dim and filename count; unknown fields and fields without a space are ignored", f(&[&rel, "m image/png", &x, "size 12", "dim 1x1", "dim 2x3", "filename a.png", "filename b.png", "alt a cat", "nospace"])),
        c("an empty filename is kept as given", f(&[&rel, "m application/pdf", &x, "size 12", "filename "])),
        c("the m value is everything after the first space", f(&[&rel, "m image/png extra", &x, "size 12"])),
        c("a PDF is a file", f(&[&format!("url /media/{X1}.pdf"), "m application/pdf", &x, "size 2048"])),
        c("audio by its MIME", f(&[&format!("url /media/{X1}.mp3"), "m audio/mpeg", &x, "size 2048"])),
        c("the type's top level ignores case", f(&[&rel, "m IMAGE/PNG", &x, "size 12"])),
        on("a relay on a port: media on the same port", "ws://127.0.0.1:8080", f(&[&format!("url http://127.0.0.1:8080/media/{X1}.png"), "m image/png", &x, "size 12", &format!("thumb http://127.0.0.1:8080/media/{X1}.thumb.png")])),
        on("a relay on a port: another port is another origin", "ws://127.0.0.1:8080", f(&[&format!("url http://127.0.0.1:8081/media/{X1}.png"), "m image/png", &x, "size 12"])),
    ]
}

fn last_field<'a>(fields: &'a [String], key: &str) -> Option<&'a str> {
    fields.iter().rev().find_map(|f| f.split_once(' ').filter(|(k, _)| *k == key).map(|(_, v)| v))
}

/// What the CLI reads from one `imeta`: `imetas` (`team_attachments.rs`), plus the `thumb` its
/// sender keeps only under `is_local_thumb_url` (the last `thumb` field, like `dim`).
fn imeta_expected(case: &Value) -> Value {
    let relay = s(case, "relay");
    let fields: Vec<String> = serde_json::from_value(case["fields"].clone()).expect("fields");
    let mut tag = vec!["imeta".to_owned()];
    tag.extend(fields.iter().cloned());
    let event = ev(&keys("02"), 9, T, "", vec![tag]);
    let parsed = ta::imetas(&event, relay);
    assert_eq!(parsed.len(), 1, "{}", s(case, "why"));
    match &parsed[0] {
        Err(()) => Value::Null,
        Ok(m) => {
            let thumb = last_field(&fields, "thumb").filter(|t| ta::is_local_thumb_url(t, relay, &m.sha256));
            json!({
                "url": m.url, "m": m.mime, "x": m.sha256, "size": m.size, "dim": m.dim, "filename": m.filename,
                "thumb": thumb, "class": m.class().as_str(),
            })
        }
    }
}

/// Leading bytes for the classifier cases (the §4.3 step-1 subset the page sniffs itself).
fn classify_cases() -> Vec<Value> {
    fn pad(mut b: Vec<u8>, n: usize) -> Vec<u8> {
        if b.len() < n {
            b.resize(n, 0);
        }
        b
    }
    fn ftyp(major: &[u8; 4], compatible: &[&[u8; 4]]) -> Vec<u8> {
        let mut payload = major.to_vec();
        payload.extend_from_slice(&[0, 0, 0, 0]);
        for c in compatible {
            payload.extend_from_slice(*c);
        }
        let mut b = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(b"ftyp");
        b.extend_from_slice(&payload);
        pad(b, 64)
    }
    let c = |why: &str, bytes: Vec<u8>| json!({ "why": why, "hex": hex::encode(bytes) });
    let png = pad(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec(), 64);
    let mut elf = b"\x7fELF\x02\x01\x01".to_vec();
    elf.resize(64, 0);
    vec![
        c("PNG", png),
        c("JPEG (JFIF)", b"\xff\xd8\xff\xe0\x00\x10JFIF\x00".to_vec()),
        c("JPEG (Exif, straight off a camera)", b"\xff\xd8\xff\xe1\x12\x34Exif\x00\x00".to_vec()),
        c("GIF89a", b"GIF89a\x01\x00\x01\x00".to_vec()),
        c("GIF87a", b"GIF87a\x01\x00\x01\x00".to_vec()),
        c("WebP", b"RIFF\x24\x00\x00\x00WEBPVP8 ".to_vec()),
        c("mp4, isom", ftyp(b"isom", &[])),
        c("mp4, mp42", ftyp(b"mp42", &[b"isom"])),
        c("an mp4 brand among the compatible ones", ftyp(b"zzzz", &[b"mp42"])),
        c("QuickTime mov", ftyp(b"qt  ", &[])),
        c("HEIC (an iPhone photo)", ftyp(b"heic", &[b"mif1"])),
        c("AVIF", ftyp(b"avif", &[b"mif1"])),
        c("M4A audio in an ftyp box", ftyp(b"M4A ", &[])),
        c("WebM", b"\x1aE\xdf\xa3\x93B\x82\x88webm".to_vec()),
        c("BMP", b"BM\x36\x00\x00\x00\x00\x00\x00\x00\x36\x00\x00\x00".to_vec()),
        c("TIFF, little endian", b"II*\x00\x08\x00\x00\x00\x00\x00\x00\x00".to_vec()),
        c("TIFF, big endian", b"MM\x00*\x00\x00\x00\x08\x00\x00\x00\x00".to_vec()),
        c("Photoshop", b"8BPS\x00\x01\x00\x00".to_vec()),
        c("an icon", b"\x00\x00\x01\x00\x01\x00\x10\x10".to_vec()),
        c("AVI", b"RIFF\x24\x00\x00\x00AVI LIST".to_vec()),
        c("Flash video", b"FLV\x01\x05\x00\x00\x00\x09".to_vec()),
        c("a Windows executable", b"MZ\x90\x00\x03\x00\x00\x00".to_vec()),
        c("a Linux executable", elf),
        c("a Mac executable (64-bit)", b"\xcf\xfa\xed\xfe\x07\x00\x00\x01".to_vec()),
        c("a Mac executable (32-bit, big endian)", b"\xfe\xed\xfa\xce\x00\x00\x00\x12".to_vec()),
        c("MP3 with ID3", b"ID3\x03\x00\x00\x00\x00\x00\x00".to_vec()),
        c("Ogg", b"OggS\x00\x02\x00\x00\x00\x00\x00\x00".to_vec()),
        c("FLAC", b"fLaC\x00\x00\x00\x22".to_vec()),
        c("WAV", b"RIFF\x24\x00\x00\x00WAVEfmt ".to_vec()),
        c("PDF", b"%PDF-1.7\n".to_vec()),
        c("ZIP", b"PK\x03\x04\x14\x00\x00\x00\x08\x00".to_vec()),
        c("plain text", b"hello, plain text".to_vec()),
        c("an empty file", vec![]),
        c("a short ELF header is not an executable to infer", b"\x7fELF\x02\x01\x01".to_vec()),
    ]
}

fn sniff_json(sniff: Sniff) -> Value {
    match sniff {
        Sniff::Accepted { class, mime } => json!({ "class": class.as_str(), "mime": mime }),
        Sniff::Refused(mime) => json!({ "refused": mime }),
    }
}

fn classify_expected(case: &Value) -> Value {
    sniff_json(ta::classify(&hex::decode(s(case, "hex")).expect("hex")))
}

fn filename_cases() -> Vec<Value> {
    let c = |why: &str, name: String| json!({ "why": why, "name": name });
    vec![
        c("a plain name", "report.pdf".into()),
        c("slashes and backslashes", "../../etc/passwd\\x".into()),
        c("control characters (C0, DEL, C1)", "a\u{0}b\u{7}c\u{1b}[31md\u{7f}e\u{85}f.png".into()),
        c("newlines and tabs", "line\none\tx.txt".into()),
        c("bidi and zero-width characters are kept (shown escaped)", "invoice\u{202e}fdp.exe".into()),
        c("empty", String::new()),
        c("spaces only", "   ".into()),
        c("a BOM is not whitespace to Rust", "\u{feff}".into()),
        c("a no-break space only", "\u{a0}".into()),
        c("300 ASCII bytes cut at 255", "a".repeat(300)),
        c("150 two-byte characters cut at a character boundary", "é".repeat(150)),
        c("an emoji across the cut is dropped whole", format!("{}\u{1F600}", "a".repeat(253))),
        c("an emoji that fits", format!("{}\u{1F600}", "a".repeat(251))),
        c("CJK names", "报告.pdf".into()),
    ]
}

fn blossom_cases() -> Vec<Value> {
    let c = |why: &str, verb: &str, x: &str, relay: &str, at: u64| json!({ "why": why, "verb": verb, "x": x, "relay": relay, "created_at": at });
    vec![
        c("an upload", "upload", X1, "wss://relay.maxplayer.ai", T),
        c("a download", "get", X1, "wss://relay.maxplayer.ai", T + 7),
        c("a relay on a port names host:port", "get", X2, "ws://127.0.0.1:8080", T),
        c("a trailing slash and uppercase host make no difference", "upload", X2, "wss://Relay.Example/", T),
    ]
}

fn blossom_expected(case: &Value) -> Value {
    let verb = match s(case, "verb") {
        "upload" => ta::Verb::Upload,
        _ => ta::Verb::Get,
    };
    let at = Timestamp::from(case["created_at"].as_u64().expect("created_at"));
    let e = ta::blossom_event(&keys("02"), verb, s(case, "x"), s(case, "relay"), at).expect("blossom event");
    let tags: Vec<Vec<String>> = e.tags.iter().map(|t| t.as_slice().to_vec()).collect();
    json!({ "id": e.id.to_hex(), "pubkey": e.pubkey.to_hex(), "kind": e.kind.as_u16(), "content": e.content, "created_at": e.created_at.as_secs(), "tags": tags })
}

/// One `setting` case: the tags of a relay-signed 39000 besides `d`.
fn setting_cases() -> Vec<Value> {
    let c = |why: &str, tags: Vec<Vec<&str>>| json!({ "why": why, "tags": tags });
    vec![
        c("no attachments tag: the default, as the relay enforces a team whose owner never chose", vec![vec!["name", "crew"]]),
        c("a bare tag: none (an owner's explicit choice)", vec![vec!["attachments"]]),
        c("the default list as the relay publishes it", vec![vec!["attachments", "image", "video", "file"]]),
        c("values come back in the relay's order", vec![vec!["attachments", "file", "image"]]),
        c("audio is kept when listed", vec![vec!["attachments", "audio"]]),
        c("unknown and differently cased values are dropped", vec![vec!["attachments", "Image", "pdf", "video"]]),
        c("only unknown values: none", vec![vec!["attachments", "sound"]]),
        c("the first attachments tag counts", vec![vec!["attachments", "file"], vec!["attachments", "image"]]),
    ]
}

/// What the CLI reads as the team's allowed types (`team_attachments`) from a relay-signed 39000
/// with the case's tags.
fn setting_expected(case: &Value) -> Value {
    let relay = keys("01");
    let channel = "aaaaaaaa-0000-4000-8000-000000000001";
    let mut tags = vec![tag(&["d", channel])];
    for t in case["tags"].as_array().expect("tags") {
        tags.push(serde_json::from_value::<Vec<String>>(t.clone()).expect("tag"));
    }
    let event = ev(&relay, 39000, T, "", tags);
    json!(team_attachments(&[event], &relay.public_key().to_hex(), channel).expect("metadata"))
}

fn attachments_file() -> Value {
    let with = |cases: Vec<Value>, key: &str, f: &dyn Fn(&Value) -> Value| -> Vec<Value> {
        cases
            .into_iter()
            .map(|mut c| {
                c[key] = f(&c);
                c
            })
            .collect()
    };
    json!({
        "about": "Team attachments in the browser chat (spec web-chat-attachments.md §8): imeta fields -> what maxplayer-core team_attachments::imetas reads (null = invalid, shown as [attachment, invalid] and never fetched), plus the thumb kept under is_local_thumb_url; leading bytes (hex) -> classify (the page sniffs a subset itself and must agree on these); file names -> sanitize_filename; fixed Blossom kind 24242 inputs (secret key 32 bytes of 02) -> the unsigned event and its id; the tags of a relay-signed 39000 -> the team's allowed types as maxplayer-team team_attachments reads them (no attachments tag is the default image, video, file; a bare tag is none), in the relay's order. Regenerate with cargo test -p maxplayer-team --test web_rules -- --ignored regenerate_web_rules.",
        "imeta": with(imeta_cases(), "expected", &imeta_expected),
        "classify": with(classify_cases(), "expected", &classify_expected),
        "filenames": with(filename_cases(), "expected", &|c| json!(ta::sanitize_filename(s(c, "name")))),
        "blossom": with(blossom_cases(), "expected", &blossom_expected),
        "setting": with(setting_cases(), "expected", &setting_expected),
    })
}

#[test]
fn attachment_cases_match_the_cli_rules() {
    let file = load("attachments.json");
    let check = |key: &str, min: usize, f: &dyn Fn(&Value) -> Value| {
        let cases = file[key].as_array().unwrap_or_else(|| panic!("attachments.json: {key}"));
        assert!(cases.len() >= min, "attachments.json lost its {key} cases");
        for case in cases {
            assert_eq!(f(case), case["expected"], "attachments.json {key}: {}", s(case, "why"));
        }
    };
    check("imeta", 30, &imeta_expected);
    check("classify", 25, &classify_expected);
    check("filenames", 10, &|c| json!(ta::sanitize_filename(s(c, "name"))));
    check("blossom", 3, &blossom_expected);
    check("setting", 8, &setting_expected);
    // The cases still cover what the spec asks for (§8).
    let imeta = file["imeta"].as_array().expect("imeta");
    assert!(imeta.iter().any(|c| c["expected"].is_null()) && imeta.iter().any(|c| !c["expected"].is_null()));
    assert!(imeta.iter().any(|c| !c["expected"].is_null() && c["expected"]["thumb"].is_null() && last_field(&serde_json::from_value::<Vec<String>>(c["fields"].clone()).unwrap(), "thumb").is_some()));
}

/// `cargo test -p maxplayer-team --test web_rules -- --ignored regenerate_web_rules` after a
/// deliberate rule change; commit the result, then update the page until web/account's tests pass.
#[test]
#[ignore = "rewrites testdata/web-rules/text.json, team.json and attachments.json"]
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
    write("attachments.json", &attachments_file());
}
