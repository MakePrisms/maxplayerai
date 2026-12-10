//! Shared web rules (docs/specs/web-team-chat.md §7.1): the service's label rule answers every case
//! in `testdata/web-rules/label.json` the same way the CLI (crates/maxplayer-core/tests/web_rules.rs)
//! and the account page (web/account/test/web-rules.test.ts) do. Pure: no database needed.

use std::path::PathBuf;

use maxplayer_registration::validate::normalize_label;
use serde_json::Value;

#[test]
fn label_cases_match_the_service_rule() {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/web-rules/label.json");
    let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()));
    let file: Value = serde_json::from_str(&text).expect("label.json");
    let cases = file["cases"].as_array().expect("cases");
    assert!(cases.len() >= 10, "label.json lost its cases");
    for case in cases {
        let input = case["input"].as_str().expect("input");
        let want = case["label"].as_str().map(str::to_owned);
        assert_eq!(normalize_label(input), want, "label.json: {}", case["why"]);
    }
}
