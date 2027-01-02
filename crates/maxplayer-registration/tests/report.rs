//! Bug reports (docs/specs/maxplayer-report.md §6) against a real Postgres: filing by a linked
//! key, the service's own redaction pass, the limits, triage paging and status, and retention.

mod common;

use common::{Resp, TestApp};
use maxplayer_registration::{api, db, report};
use nostr::{Keys, ToBech32};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const HEX64: &str = "5fda3774ed565fd500ae7e4289f839a0f06dc2aee4cc19a1acf783b77bfe73ec";

fn body(summary: &str) -> Value {
    json!({
        "v": 1,
        "summary": summary,
        "client": { "version": "0.8.6", "os": "linux", "surface": "cli" },
        "errors": [{ "id": "err_1", "at": 1797577200_i64, "command": "award_claim",
                     "code": "relay_timeout", "message": "timed out" }]
    })
}

async fn linked(app: &TestApp, email: &str) -> Keys {
    let k = Keys::generate();
    let r = app.link(&k, email, "agent").await;
    assert_eq!(r.status, 200, "{:?}", r.body);
    k
}

async fn file(app: &TestApp, who: &Keys, body: Value) -> Resp {
    app.post(who, api::PATH_REPORT, body).await
}

/// File and return the new id.
async fn filed(app: &TestApp, who: &Keys, summary: &str) -> String {
    let r = file(app, who, body(summary)).await;
    assert_eq!(r.status, 201, "{:?}", r.body);
    let id = r.body["id"].as_str().unwrap().to_string();
    assert!(report::is_report_id(&id), "{id}");
    id
}

async fn stored(app: &TestApp, id: &str) -> (Value, String, Option<String>, String) {
    let row: (String, String, Option<String>, String) = sqlx::query_as(
        "SELECT payload::text, status, fingerprint, pubkey FROM reports WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&app.db)
    .await
    .unwrap();
    (serde_json::from_str(&row.0).unwrap(), row.1, row.2, row.3)
}

/// An app whose triage key is listed by npub (hex works too: config unit test).
async fn triage_app() -> (TestApp, Keys) {
    let triage = Keys::generate();
    let npub = triage.public_key().to_bech32().unwrap();
    let app = TestApp::start_with(move |c| c.reports.triage_pubkeys = vec![npub]).await;
    (app, triage)
}

fn ids(r: &Resp) -> Vec<String> {
    r.body["reports"]
        .as_array()
        .unwrap_or_else(|| panic!("{:?}", r.body))
        .iter()
        .map(|x| x["id"].as_str().unwrap().to_string())
        .collect()
}

const REPORTS: &str = "SELECT count(*) FROM reports";

// ------------------------------------------------------------------ filing

#[tokio::test]
async fn a_linked_key_files_and_the_service_scrubs_what_the_client_missed() {
    let app = TestApp::start().await;
    // Unlinked: refused before anything is stored (§6 "Linked keys only").
    let stranger = Keys::generate();
    let r = file(&app, &stranger, body("x")).await;
    assert_eq!(r.status, 403, "{:?}", r.body);
    assert_eq!(r.body["error"], "not_linked");
    assert!(
        r.body["message"]
            .as_str()
            .unwrap()
            .contains("maxplayer account link")
    );
    assert_eq!(app.count(REPORTS).await, 0);

    let agent = linked(&app, "reporter@example.com").await;
    let mut b =
        body("collect fails; token ghp_16C7e42F292c6912E7710c838347Ae178B4a in /home/alice/x");
    b["home"] = json!({ "role": "buyer", "relay": "wss://relay.maxplayer.ai",
                        "mint": "https://mint.minibits.cash/Bitcoin", "nix": false });
    b["job"] = json!({ "id": "job-1", "event_ids": [HEX64], "seller": HEX64, "price_sats": 2100,
                       "content": { "prompt": "write to bob@example.org" } });
    b["redactions"] = json!({ "email": 0, "path": 2 });
    let r = file(&app, &agent, b.clone()).await;
    assert_eq!(r.status, 201, "{:?}", r.body);
    let id = r.body["id"].as_str().unwrap().to_string();
    assert!(report::is_report_id(&id), "{id}");
    assert_eq!(r.body, json!({ "id": id }));

    let (payload, status, fingerprint, pubkey) = stored(&app, &id).await;
    assert_eq!(status, "new");
    assert_eq!(pubkey, agent.public_key().to_hex());
    assert_eq!(
        payload["summary"],
        "collect fails; token [redacted:token] in ~/x"
    );
    assert_eq!(
        payload["job"]["content"]["prompt"],
        "write to [redacted:email]"
    );
    // What triage needs is kept as sent.
    assert_eq!(payload["job"]["seller"], HEX64);
    assert_eq!(payload["job"]["event_ids"][0], HEX64);
    assert_eq!(payload["job"]["price_sats"], 2100);
    assert_eq!(payload["home"], b["home"]);
    assert_eq!(payload["redactions"], b["redactions"]);
    assert_eq!(payload["errors"], b["errors"]);
    // §9: sha256(code \n command \n version) of the first error.
    let want = hex::encode(Sha256::digest(b"relay_timeout\naward_claim\n0.8.6"));
    assert_eq!(fingerprint.as_deref(), Some(want.as_str()));
    // The account email is never copied into the report.
    let raw: String = sqlx::query_scalar("SELECT payload::text FROM reports")
        .fetch_one(&app.db)
        .await
        .unwrap();
    assert!(!raw.contains("reporter@example.com") && !raw.contains("ghp_"));

    // No error entry, no fingerprint.
    let mut b = body("no error this time");
    b.as_object_mut().unwrap().remove("errors");
    let r = file(&app, &agent, b).await;
    assert_eq!(r.status, 201, "{:?}", r.body);
    let (payload, _, fingerprint, _) = stored(&app, r.body["id"].as_str().unwrap()).await;
    assert_eq!(fingerprint, None);
    assert_eq!(payload.get("kind"), None, "a bug report names no kind");

    // Feedback is stored with its kind, which is how triage tells it from a bug.
    let mut b = body("let me pick the model per job");
    b.as_object_mut().unwrap().remove("errors");
    b["kind"] = json!("feedback");
    let r = file(&app, &agent, b).await;
    assert_eq!(r.status, 201, "{:?}", r.body);
    let (payload, _, _, _) = stored(&app, r.body["id"].as_str().unwrap()).await;
    assert_eq!(payload["kind"], "feedback");
}

#[tokio::test]
async fn bad_reports_are_refused_and_use_none_of_the_quota() {
    let app = TestApp::start().await;
    let agent = linked(&app, "bad@example.com").await;
    let cases: Vec<(Value, &str)> = vec![
        (
            json!({ "v": 2, "summary": "x", "client": { "version": "1" } }),
            "unsupported_report_version",
        ),
        (
            json!({ "summary": "x", "client": { "version": "1" } }),
            "unsupported_report_version",
        ),
        (
            {
                let mut b = body("x");
                b["log_tail"] = json!(vec!["line"; report::MAX_LOG_TAIL_LINES + 1]);
                b
            },
            "invalid_body",
        ),
        (
            {
                let mut b = body("x");
                b["log_tail"] = json!("one blob instead of lines");
                b
            },
            "invalid_body",
        ),
        (
            {
                let mut b = body("x");
                b["client"]["env"] = json!({ "HOME": "/x" });
                b
            },
            "invalid_body",
        ),
        (
            {
                let mut b = body("x");
                b["job"] = json!({ "id": "j", "wallet": 1 });
                b
            },
            "invalid_body",
        ),
        (
            {
                let mut b = body("x");
                b.as_object_mut().unwrap().remove("client");
                b
            },
            "invalid_body",
        ),
        (
            {
                let mut b = body("x");
                b["kind"] = json!("praise");
                b
            },
            "invalid_body",
        ),
        (body("   "), "invalid_summary"),
        (
            body(&"x".repeat(report::MAX_SUMMARY_CHARS + 1)),
            "invalid_summary",
        ),
        (
            {
                let mut b = body("x");
                let e = b["errors"][0].clone();
                b["errors"] = json!(vec![e; 6]);
                b
            },
            "too_many_errors",
        ),
    ];
    for (b, code) in cases {
        let r = file(&app, &agent, b.clone()).await;
        assert_eq!(
            (r.status, r.body["error"].as_str()),
            (400, Some(code)),
            "{b}"
        );
    }
    // Not JSON at all (still correctly signed).
    let raw = b"summary=x".to_vec();
    let auth = app.auth(&agent, api::PATH_REPORT, "POST", Some(&raw));
    let r = app
        .send("POST", api::PATH_REPORT, Some(auth), Some(raw), &[])
        .await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (400, Some("invalid_body"))
    );
    assert_eq!(app.count(REPORTS).await, 0);

    // None of that counted: five go through, the sixth is over the per-key hourly limit.
    for i in 0..5 {
        filed(&app, &agent, &format!("report {i}")).await;
    }
    let r = file(&app, &agent, body("sixth")).await;
    assert_eq!(r.status, 429, "{:?}", r.body);
    assert_eq!(r.body["error"], "rate_limited");
    assert_eq!(r.body["retry_after_secs"], 3600);
    assert_eq!(r.headers["retry-after"], "3600");
    app.state.clock.advance(3601);
    filed(&app, &agent, "an hour later").await;
    assert_eq!(app.count(REPORTS).await, 6);
}

#[tokio::test]
async fn a_report_is_at_most_64_kib() {
    let app = TestApp::start().await;
    let agent = linked(&app, "big@example.com").await;
    let sized = |n: usize| {
        let mut b = body("big");
        b["job"] = json!({ "id": "j", "content": "" });
        let base = b.to_string().len();
        b["job"]["content"] = json!("a".repeat(n - base));
        assert_eq!(b.to_string().len(), n);
        b
    };
    let r = file(&app, &agent, sized(api::MAX_BODY)).await;
    assert_eq!(r.status, 201, "{:?}", r.body);
    let r = file(&app, &agent, sized(api::MAX_BODY + 1)).await;
    assert_eq!(r.status, 413, "{:?}", r.body);
    assert_eq!(r.body["error"], "report_too_large");
    assert_eq!(app.count(REPORTS).await, 1);
}

#[tokio::test]
async fn a_daemon_report_with_a_log_tail_is_stored_scrubbed() {
    let app = TestApp::start().await;
    let seat = linked(&app, "seat@example.com").await;
    // §12.3: generated summary, `daemon` surface, no job content, the triggering ring entry.
    let mut b = json!({
        "v": 1,
        "summary": "seller daemon: execution_failed on job job-9",
        "client": { "version": "0.9.0", "os": "linux", "surface": "daemon" },
        "job": { "id": "job-9", "event_ids": [HEX64], "state": "failed", "price_sats": 100,
                 "content": null },
        "errors": [{ "id": "err_9", "at": 1797577200_i64, "command": "serve",
                     "code": "execution_failed", "message": "agent exited 1" }],
        "redactions": { "path": 1 }
    });
    let mut tail: Vec<String> = (0..report::MAX_LOG_TAIL_LINES - 3)
        .map(|i| format!("seller node: offer job-9 step {i}"))
        .collect();
    // What the client's redactor missed (§4): the server catches it in the log lines too.
    tail.push("seller node: workdir /home/seat/jobs/job-9".into());
    tail.push("seller node WARN: result publish failed: Authorization: Nostr eyJpZCI6IjEy".into());
    tail.push(format!(
        "seller node: paid {HEX64} 100 sats; refund via ghp_16C7e42F292c6912E7710c838347Ae178B4a"
    ));
    b["log_tail"] = json!(tail);

    let r = file(&app, &seat, b.clone()).await;
    assert_eq!(r.status, 201, "{:?}", r.body);
    let id = r.body["id"].as_str().unwrap().to_string();
    let (payload, status, fingerprint, _) = stored(&app, &id).await;
    assert_eq!(status, "new");
    assert_eq!(payload["client"]["surface"], "daemon");
    let lines = payload["log_tail"].as_array().unwrap();
    assert_eq!(lines.len(), report::MAX_LOG_TAIL_LINES);
    // Clean lines are stored as sent, in order.
    assert_eq!(&lines[..197], &b["log_tail"].as_array().unwrap()[..197]);
    assert_eq!(lines[197], "seller node: workdir ~/jobs/job-9");
    assert_eq!(
        lines[198],
        "seller node WARN: result publish failed: Authorization: [redacted:bearer]"
    );
    assert_eq!(
        lines[199],
        format!("seller node: paid {HEX64} 100 sats; refund via [redacted:token]")
    );
    let raw: String = sqlx::query_scalar("SELECT payload::text FROM reports WHERE id = $1")
        .bind(&id)
        .fetch_one(&app.db)
        .await
        .unwrap();
    assert!(!raw.contains("/home/seat") && !raw.contains("ghp_") && !raw.contains("eyJpZCI6"));
    // Grouped like any other report (§9, §12.5).
    let want = hex::encode(Sha256::digest(b"execution_failed\nserve\n0.9.0"));
    assert_eq!(fingerprint.as_deref(), Some(want.as_str()));

    // 200 lines or fewer is not a pass on size: the 64 KiB body limit still applies.
    let sized = |n: usize| {
        let mut b = b.clone();
        b["log_tail"] = json!(vec![""; 100]);
        let per = (n - b.to_string().len()) / 100;
        let mut lines = vec!["a".repeat(per); 100];
        lines[0].push_str(&"a".repeat(n - b.to_string().len() - per * 100));
        b["log_tail"] = json!(lines);
        assert_eq!(b.to_string().len(), n);
        b
    };
    let r = file(&app, &seat, sized(api::MAX_BODY)).await;
    assert_eq!(r.status, 201, "{:?}", r.body);
    let r = file(&app, &seat, sized(api::MAX_BODY + 1)).await;
    assert_eq!(r.status, 413, "{:?}", r.body);
    assert_eq!(r.body["error"], "report_too_large");
    assert_eq!(app.count(REPORTS).await, 2);
}

#[tokio::test]
async fn per_email_daily_limit_spans_all_keys_of_the_account() {
    let app = TestApp::start_with(|c| c.limits.reports_per_email_per_day = 3).await;
    let a = linked(&app, "same@example.com").await;
    app.state.clock.advance(61);
    let b = linked(&app, "same@example.com").await;
    filed(&app, &a, "1").await;
    filed(&app, &a, "2").await;
    filed(&app, &b, "3").await;
    let r = file(&app, &b, body("4")).await;
    assert_eq!(r.status, 429, "{:?}", r.body);
    assert_eq!(r.body["retry_after_secs"], 86_400);
    // The hourly buckets have emptied; the daily one has not.
    app.state.clock.advance(2 * 3600);
    assert_eq!(file(&app, &b, body("4")).await.status, 429);
    app.state.clock.advance(22 * 3600);
    filed(&app, &b, "a day later").await;
    // Another account is not affected.
    let c = linked(&app, "other@example.com").await;
    filed(&app, &c, "other").await;
}

#[tokio::test]
async fn per_ip_hourly_limit() {
    let app = TestApp::start_with(|c| c.limits.reports_per_ip_per_hour = 4).await;
    let a = linked(&app, "a@example.com").await;
    let b = linked(&app, "b@example.com").await;
    for i in 0..3 {
        filed(&app, &a, &format!("a{i}")).await;
    }
    filed(&app, &b, "b0").await;
    let r = file(&app, &b, body("b1")).await;
    assert_eq!(r.status, 429, "{:?}", r.body);
    assert_eq!(r.body["retry_after_secs"], 3600);
}

#[tokio::test]
async fn concurrent_reports_get_increasing_ids() {
    let (app, triage) = triage_app().await;
    let a = linked(&app, "c1@example.com").await;
    let b = linked(&app, "c2@example.com").await;
    app.state.clock.freeze(); // every id in the same millisecond
    let (r1, r2, r3, r4) = tokio::join!(
        file(&app, &a, body("1")),
        file(&app, &b, body("2")),
        file(&app, &a, body("3")),
        file(&app, &b, body("4")),
    );
    let mut sent: Vec<String> = [r1, r2, r3, r4]
        .iter()
        .map(|r| {
            assert_eq!(r.status, 201, "{:?}", r.body);
            r.body["id"].as_str().unwrap().to_string()
        })
        .collect();
    sent.sort();
    sent.dedup();
    assert_eq!(sent.len(), 4);
    let r = app.get(&triage, api::PATH_REPORT_TRIAGE).await;
    assert_eq!(ids(&r), sent);
}

// ------------------------------------------------------------------ triage

#[tokio::test]
async fn triage_lists_pages_and_sets_status() {
    let (app, triage) = triage_app().await;
    let agent = linked(&app, "t@example.com").await;
    let r1 = filed(&app, &agent, "first").await;
    let r2 = filed(&app, &agent, "second").await;
    let r3 = filed(&app, &agent, "third").await;
    assert!(r1 < r2 && r2 < r3);

    // Only a listed key reads.
    let r = app.get(&agent, api::PATH_REPORT_TRIAGE).await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (403, Some("not_triage"))
    );

    let r = app.get(&triage, api::PATH_REPORT_TRIAGE).await;
    assert_eq!(r.status, 200, "{:?}", r.body);
    assert_eq!(ids(&r), [r1.as_str(), r2.as_str(), r3.as_str()]);
    assert_eq!(r.body["next_after"], r3.as_str());
    let first = &r.body["reports"][0];
    assert_eq!(first["status"], "new");
    assert_eq!(first["pubkey"], agent.public_key().to_hex());
    assert_eq!(first["payload"]["summary"], "first");
    assert_eq!(first["fingerprint"].as_str().unwrap().len(), 64);
    assert!(first["created_at"].as_str().unwrap().contains('T'));

    // Paging: limit, then after=<last id>, then an empty page that keeps the cursor.
    let p = format!("{}?limit=2", api::PATH_REPORT_TRIAGE);
    let r = app.get(&triage, &p).await;
    assert_eq!(ids(&r), [r1.as_str(), r2.as_str()]);
    assert_eq!(r.body["next_after"], r2.as_str());
    let p = format!("{}?after={r2}&limit=2", api::PATH_REPORT_TRIAGE);
    assert_eq!(ids(&app.get(&triage, &p).await), [r3.as_str()]);
    let p = format!("{}?after={r3}", api::PATH_REPORT_TRIAGE);
    let r = app.get(&triage, &p).await;
    assert_eq!(ids(&r), Vec::<String>::new());
    assert_eq!(r.body["next_after"], r3.as_str());
    let r = app
        .get(&triage, &format!("{}?after=", api::PATH_REPORT_TRIAGE))
        .await;
    assert_eq!(ids(&r).len(), 3, "an empty after is the start");

    for q in [
        "after=nope",
        "limit=0",
        "limit=101",
        "limit=x",
        "status=new",
    ] {
        let r = app
            .get(&triage, &format!("{}?{q}", api::PATH_REPORT_TRIAGE))
            .await;
        assert_eq!(
            (r.status, r.body["error"].as_str()),
            (400, Some("invalid_query")),
            "{q}"
        );
    }
    // The signed URL must carry the query (NIP-98 "absolute URL").
    let auth = app.auth(&triage, api::PATH_REPORT_TRIAGE, "GET", None);
    let p = format!("{}?limit=2", api::PATH_REPORT_TRIAGE);
    let r = app.send("GET", &p, Some(auth), None, &[]).await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (401, Some("url_mismatch"))
    );

    // Status.
    let path = |id: &str| format!("{}/{id}", api::PATH_REPORT_TRIAGE);
    let r = app
        .post(&triage, &path(&r1), json!({ "status": "triaged" }))
        .await;
    assert_eq!(r.status, 200, "{:?}", r.body);
    assert_eq!(r.body, json!({ "id": r1, "status": "triaged" }));
    assert_eq!(stored(&app, &r1).await.1, "triaged");
    for s in ["fixed", "wontfix", "duplicate", "new"] {
        let r = app.post(&triage, &path(&r2), json!({ "status": s })).await;
        assert_eq!(r.status, 200, "{s}: {:?}", r.body);
    }
    let r = app.get(&triage, api::PATH_REPORT_TRIAGE).await;
    assert_eq!(r.body["reports"][0]["status"], "triaged");

    let r = app
        .post(&triage, &path(&r1), json!({ "status": "closed" }))
        .await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (400, Some("invalid_status"))
    );
    let r = app
        .post(
            &triage,
            &path(&r1),
            json!({ "status": "fixed", "note": "x" }),
        )
        .await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (400, Some("invalid_body"))
    );
    let r = app
        .post(&triage, &path("rpt_x"), json!({ "status": "fixed" }))
        .await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (400, Some("invalid_report_id"))
    );
    let r = app
        .post(
            &triage,
            &path("rpt_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            json!({ "status": "fixed" }),
        )
        .await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (404, Some("report_not_found"))
    );
    let r = app
        .post(&agent, &path(&r3), json!({ "status": "fixed" }))
        .await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (403, Some("not_triage"))
    );
    assert_eq!(stored(&app, &r3).await.1, "new");
}

#[tokio::test]
async fn triage_without_a_configured_key_is_unavailable_but_filing_works() {
    let app = TestApp::start().await;
    let agent = linked(&app, "n@example.com").await;
    let id = filed(&app, &agent, "x").await;
    let r = app.get(&Keys::generate(), api::PATH_REPORT_TRIAGE).await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (503, Some("triage_not_configured"))
    );
    let r = app
        .post(
            &Keys::generate(),
            &format!("{}/{id}", api::PATH_REPORT_TRIAGE),
            json!({ "status": "fixed" }),
        )
        .await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (503, Some("triage_not_configured"))
    );
}

#[tokio::test]
async fn disabled_reports_answer_503_everywhere() {
    let app = TestApp::start_with(|c| c.reports.enabled = false).await;
    let agent = linked(&app, "d@example.com").await;
    let r = file(&app, &agent, body("x")).await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (503, Some("reports_disabled"))
    );
    let r = app.get(&agent, api::PATH_REPORT_TRIAGE).await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (503, Some("reports_disabled"))
    );
    let p = format!("{}/rpt_01ARZ3NDEKTSV4RRFFQ69G5FAV", api::PATH_REPORT_TRIAGE);
    let r = app.post(&agent, &p, json!({ "status": "fixed" })).await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (503, Some("reports_disabled"))
    );
}

// ------------------------------------------------------------------ retention

#[tokio::test]
async fn cleanup_removes_reports_after_180_days() {
    let app = TestApp::start().await;
    let agent = linked(&app, "old@example.com").await;
    let old = filed(&app, &agent, "old").await;
    app.state.clock.advance(179 * 86_400);
    db::cleanup(&app.db, app.state.now()).await.unwrap();
    assert_eq!(app.count(REPORTS).await, 1, "179 days: kept");
    app.state.clock.advance(2 * 86_400);
    let new = filed(&app, &agent, "new").await;
    db::cleanup(&app.db, app.state.now()).await.unwrap();
    let left: Vec<String> = sqlx::query_scalar("SELECT id FROM reports")
        .fetch_all(&app.db)
        .await
        .unwrap();
    assert_eq!(left, [new]);
    assert_ne!(left[0], old);
}
