//! Shared web rules (docs/specs/web-team-chat.md §7.1). The account page (web/account) re-implements a
//! few of the CLI's rules in TypeScript; both sides read the same committed cases under
//! `testdata/web-rules/`, so a rule changed on one side fails here or in
//! `web/account/test/web-rules.test.ts` until the file and the other side match. CI never
//! regenerates the files.
#![cfg(feature = "wallet")]

use std::path::PathBuf;

use base64::Engine as _;
use maxplayer_core::registration::{authorization, normalize_label};
use nostr_sdk::prelude::{Event, JsonUtil, Keys, SecretKey, Timestamp};
use serde_json::Value;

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

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} missing in {v}"))
}

#[test]
fn label_cases_match_the_cli_rule() {
    let file = load("label.json");
    let cases = file["cases"].as_array().expect("cases");
    assert!(cases.len() >= 10, "label.json lost its cases");
    for case in cases {
        let want = case["label"].as_str().map(str::to_owned);
        assert_eq!(
            normalize_label(s(case, "input")),
            want,
            "label.json: {}",
            s(case, "why")
        );
    }
}

/// The event `authorization` puts in the header for one case.
fn build(keys: &Keys, case: &Value) -> Event {
    let body = case["body"].as_str().map(str::as_bytes);
    let created_at = case["created_at"].as_u64().expect("created_at");
    let header = authorization(
        keys,
        s(case, "url"),
        s(case, "method"),
        body,
        Timestamp::from(created_at),
        s(case, "nonce"),
    )
    .expect("authorization");
    let b64 = header.strip_prefix("Nostr ").expect("Nostr scheme");
    let json = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("base64");
    Event::from_json(json).expect("event JSON")
}

fn keys(file: &Value) -> Keys {
    Keys::new(SecretKey::from_hex(s(file, "secret_key")).expect("secret key"))
}

fn expected(ev: &Event) -> Value {
    let v = serde_json::to_value(ev).expect("event");
    serde_json::json!({
        "id": v["id"], "pubkey": v["pubkey"], "created_at": v["created_at"],
        "kind": v["kind"], "tags": v["tags"], "content": v["content"],
    })
}

#[test]
fn nip98_cases_match_the_cli_authorization() {
    let file = load("nip98.json");
    let keys = keys(&file);
    let cases = file["cases"].as_array().expect("cases");
    assert!(cases.len() >= 3, "nip98.json lost its cases");
    for case in cases {
        let ev = build(&keys, case);
        ev.verify().expect("signature");
        assert_eq!(
            expected(&ev),
            case["expected"],
            "nip98.json: {}",
            s(case, "why")
        );
    }
}

/// `cargo test -p maxplayer-core --features wallet --test web_rules -- --ignored regenerate_web_rules`
/// after a deliberate change to how the CLI builds NIP-98 events; commit the result, then update the
/// page until web/account's tests pass again.
#[test]
#[ignore = "rewrites testdata/web-rules/nip98.json"]
fn regenerate_web_rules() {
    let mut file = load("nip98.json");
    let keys = keys(&file);
    for case in file["cases"].as_array_mut().expect("cases") {
        let ev = build(&keys, case);
        case["expected"] = expected(&ev);
    }
    let text = serde_json::to_string_pretty(&file).expect("json") + "\n";
    std::fs::write(path("nip98.json"), text).expect("write nip98.json");
}
