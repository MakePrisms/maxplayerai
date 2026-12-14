//! CORS for the browser account page: off by default; when `cors_allowed_origins` lists an origin,
//! the four browser routes (link request, confirm, status, team join) answer its preflight and
//! carry `Access-Control-Allow-Origin` on every answer, errors included. Other routes and other
//! origins never get one.

mod common;

use common::TestApp;
use maxplayer_registration::api;
use nostr::Keys;
use reqwest::Method;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};

const PAGE: &str = "https://account.maxplayer.ai";

/// The four routes and the method the page uses on each.
const BROWSER_ROUTES: [(&str, &str); 4] = [
    (api::PATH_LINK_REQUEST, "POST"),
    (api::PATH_LINK_CONFIRM, "POST"),
    (api::PATH_STATUS, "GET"),
    (api::PATH_TEAM_JOIN, "POST"),
];

/// Everything else the service routes.
const OTHER_ROUTES: [(&str, &str); 5] = [
    (api::PATH_MARKETING, "POST"),
    (api::PATH_WEBHOOK, "POST"),
    (api::PATH_HEALTH, "GET"),
    (api::PATH_TEAM_INVITE, "POST"),
    (api::PATH_TEAM_REVOKE, "POST"),
];

fn link_body(email: &str) -> Value {
    json!({ "email": email, "label": "web", "terms_version": "20261029", "privacy_version": "20261029" })
}

async fn with_cors() -> TestApp {
    TestApp::start_with(|c| c.cors_allowed_origins = vec![PAGE.to_string()]).await
}

/// A browser preflight for a signed JSON call to `path`.
async fn preflight(app: &TestApp, path: &str, method: &str, origin: &str) -> (u16, HeaderMap) {
    let resp = app
        .http
        .request(Method::OPTIONS, format!("{}{path}", app.base))
        .header("origin", origin)
        .header("access-control-request-method", method)
        .header(
            "access-control-request-headers",
            "authorization, content-type",
        )
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.headers().clone())
}

/// A signed POST sent the way the page sends it, with an `Origin` header.
async fn post_from(
    app: &TestApp,
    origin: &str,
    keys: &Keys,
    path: &str,
    body: Value,
) -> common::Resp {
    let b = body.to_string().into_bytes();
    let auth = app.auth(keys, path, "POST", Some(&b));
    app.send(
        "POST",
        path,
        Some(auth),
        Some(b),
        &[("origin", origin.to_string())],
    )
    .await
}

fn acao(h: &HeaderMap) -> Option<&str> {
    h.get("access-control-allow-origin")
        .map(|v| v.to_str().unwrap())
}

/// Comma-separated header values, lowercased, as a list.
fn list(h: &HeaderMap, name: &str) -> Vec<String> {
    h.get_all(name)
        .iter()
        .flat_map(|v| v.to_str().unwrap().split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn no_cors_headers(h: &HeaderMap) -> bool {
    !h.keys().any(|k| k.as_str().starts_with("access-control-"))
}

#[tokio::test]
async fn without_config_nothing_changes() {
    let app = TestApp::start().await;
    assert!(app.state.cfg.cors_allowed_origins.is_empty());
    for (path, method) in BROWSER_ROUTES.iter().chain(OTHER_ROUTES.iter()) {
        let (status, h) = preflight(&app, path, method, PAGE).await;
        assert_eq!(status, 405, "{path}: a preflight is not answered");
        assert!(no_cors_headers(&h), "{path}: {h:?}");
    }
    let agent = Keys::generate();
    let r = post_from(
        &app,
        PAGE,
        &agent,
        api::PATH_LINK_REQUEST,
        link_body("you@example.com"),
    )
    .await;
    assert_eq!(r.status, 202, "{:?}", r.body);
    assert!(no_cors_headers(&r.headers), "{:?}", r.headers);
}

#[tokio::test]
async fn a_listed_origin_gets_its_preflight_answered_on_each_browser_route() {
    let app = with_cors().await;
    assert_eq!(api::CORS_MAX_AGE_SECS, 600);
    for (path, method) in BROWSER_ROUTES {
        let (status, h) = preflight(&app, path, method, PAGE).await;
        assert!((200..300).contains(&status), "{path}: {status}");
        assert_eq!(acao(&h), Some(PAGE), "{path}: echoes the origin, never *");
        assert_eq!(
            list(&h, "access-control-allow-methods"),
            ["get", "post"],
            "{path}"
        );
        assert_eq!(
            list(&h, "access-control-allow-headers"),
            ["authorization", "content-type"],
            "{path}"
        );
        assert_eq!(
            h.get("access-control-max-age").unwrap(),
            &api::CORS_MAX_AGE_SECS.to_string(),
            "{path}"
        );
        assert!(
            list(&h, "vary").contains(&"origin".to_string()),
            "{path}: {h:?}"
        );
        assert!(
            h.get("access-control-allow-credentials").is_none(),
            "{path}: no credentials"
        );
    }
}

#[tokio::test]
async fn the_page_can_read_a_successful_signup() {
    let app = with_cors().await;
    let agent = Keys::generate();
    let r = post_from(
        &app,
        PAGE,
        &agent,
        api::PATH_LINK_REQUEST,
        link_body("you@example.com"),
    )
    .await;
    assert_eq!(r.status, 202, "{:?}", r.body);
    assert_eq!(acao(&r.headers), Some(PAGE));
    assert!(list(&r.headers, "vary").contains(&"origin".to_string()));

    let code = app.last_code("you@example.com");
    let body = json!({ "code": code, "entered_by": "human" });
    let r = post_from(&app, PAGE, &agent, api::PATH_LINK_CONFIRM, body).await;
    assert_eq!(r.status, 200, "{:?}", r.body);
    assert_eq!(acao(&r.headers), Some(PAGE));

    let auth = app.auth(&agent, api::PATH_STATUS, "GET", None);
    let origin = [("origin", PAGE.to_string())];
    let r = app
        .send("GET", api::PATH_STATUS, Some(auth), None, &origin)
        .await;
    assert_eq!(r.status, 200, "{:?}", r.body);
    assert_eq!(r.body["relay_member"], "added");
    assert_eq!(acao(&r.headers), Some(PAGE));
}

#[tokio::test]
async fn error_answers_carry_the_header_so_the_page_can_read_them() {
    let app = with_cors().await;
    let agent = Keys::generate();
    let origin = [("origin", PAGE.to_string())];

    // NIP-98 failure: no Authorization header.
    let body = link_body("you@example.com").to_string().into_bytes();
    let r = app
        .send("POST", api::PATH_LINK_REQUEST, None, Some(body), &origin)
        .await;
    assert_eq!(r.status, 401, "{:?}", r.body);
    assert_eq!(acao(&r.headers), Some(PAGE));

    // Refused body.
    let r = post_from(
        &app,
        PAGE,
        &agent,
        api::PATH_LINK_REQUEST,
        link_body("not an email"),
    )
    .await;
    assert_eq!(
        (r.status, r.body["error"].clone()),
        (400, json!("invalid_email"))
    );
    assert_eq!(acao(&r.headers), Some(PAGE));

    // Rate limit: the page reads the wait from the JSON, not from Retry-After.
    let r = post_from(
        &app,
        PAGE,
        &agent,
        api::PATH_LINK_REQUEST,
        link_body("you@example.com"),
    )
    .await;
    assert_eq!(r.status, 202, "{:?}", r.body);
    let r = post_from(
        &app,
        PAGE,
        &agent,
        api::PATH_LINK_REQUEST,
        link_body("you@example.com"),
    )
    .await;
    assert_eq!(r.status, 429, "{:?}", r.body);
    assert!(r.body["retry_after_secs"].as_i64().unwrap() > 0);
    assert_eq!(acao(&r.headers), Some(PAGE));

    // Wrong code.
    let code = app.last_code("you@example.com");
    let wrong = if code == "000000" { "111111" } else { "000000" };
    let body = json!({ "code": wrong, "entered_by": "human" });
    let r = post_from(&app, PAGE, &agent, api::PATH_LINK_CONFIRM, body).await;
    assert_eq!(
        (r.status, r.body["error"].clone()),
        (400, json!("wrong_code"))
    );
    assert_eq!(acao(&r.headers), Some(PAGE));

    // A team/join refusal (key not linked).
    let body = json!({ "token": "not-a-token" });
    let r = post_from(&app, PAGE, &Keys::generate(), api::PATH_TEAM_JOIN, body).await;
    assert_eq!(
        (r.status, r.body["error"].clone()),
        (403, json!("not_registered"))
    );
    assert_eq!(acao(&r.headers), Some(PAGE));

    // A wrong method (axum's own 405) on a browser route.
    let r = app
        .send("GET", api::PATH_LINK_REQUEST, None, None, &origin)
        .await;
    assert_eq!(r.status, 405, "{:?}", r.body);
    assert_eq!(acao(&r.headers), Some(PAGE));

    // An oversized body is refused inside the same layer.
    let big = json!({ "code": "x".repeat(70 * 1024) });
    let r = post_from(&app, PAGE, &agent, api::PATH_LINK_CONFIRM, big).await;
    assert_eq!(r.status, 413, "{:?}", r.body);
    assert_eq!(acao(&r.headers), Some(PAGE));
}

#[tokio::test]
async fn other_origins_get_no_allow_origin() {
    let app = with_cors().await;
    for origin in [
        "https://evil.example",
        "https://account.maxplayer.ai.evil.example",
        "http://account.maxplayer.ai",
        "https://www.maxplayer.ai",
        "https://Account.maxplayer.ai",
        "https://account.maxplayer.ai:443",
        "https://account.maxplayer.ai/",
        "null",
    ] {
        for (path, method) in BROWSER_ROUTES {
            let (_, h) = preflight(&app, path, method, origin).await;
            assert_eq!(acao(&h), None, "{origin} {path}");
        }
        let body = json!({ "token": "x" });
        let r = post_from(&app, origin, &Keys::generate(), api::PATH_TEAM_JOIN, body).await;
        assert_eq!(r.status, 403, "still served: CORS is not authentication");
        assert_eq!(acao(&r.headers), None, "{origin}");
        // A shared cache must not hand this answer to the listed page (or the reverse).
        assert!(
            list(&r.headers, "vary").contains(&"origin".to_string()),
            "{origin}"
        );
    }
}

#[tokio::test]
async fn other_routes_never_answer_a_page() {
    let app = with_cors().await;
    for (path, method) in OTHER_ROUTES {
        let (status, h) = preflight(&app, path, method, PAGE).await;
        assert_eq!(status, 405, "{path}");
        assert!(no_cors_headers(&h), "{path}: {h:?}");
    }
    let origin = [("origin", PAGE.to_string())];
    let r = app.send("GET", api::PATH_HEALTH, None, None, &origin).await;
    assert_eq!(r.status, 200);
    assert!(no_cors_headers(&r.headers), "{:?}", r.headers);
    let body = json!({ "channel": "x" });
    let r = post_from(&app, PAGE, &Keys::generate(), api::PATH_TEAM_INVITE, body).await;
    assert!(r.status >= 400, "{:?}", r.body);
    assert!(no_cors_headers(&r.headers), "{:?}", r.headers);
}
