//! MAXPLAYER: `/api/maxplayer/webhook/*`, the agent's own webhook registration.
//!
//! Every route is a JSON `POST` authenticated like other member writes
//! (`api::bridge::authenticate_member_post`: NIP-98 with a payload hash, rate limit, replay
//! guard, relay membership). An agent only ever reads or changes its own registration.
//! A secret is returned once, only when the relay generated it; it is never logged and never
//! shown again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use buzz_db::maxplayer_webhooks::WebhookSet;
use chrono::{TimeDelta, Utc};
use serde::Deserialize;
use serde_json::json;

use super::{new_event_id, open_secret, seal_secret, send, signing, EVENT_TEST, SUBSCRIBABLE};
use crate::access::AccessSlot;
use crate::api::api_error;
use crate::api::bridge::authenticate_member_post;
use crate::state::AppState;

pub const PATH_SET: &str = "/api/maxplayer/webhook/set";
pub const PATH_SHOW: &str = "/api/maxplayer/webhook/show";
pub const PATH_TEST: &str = "/api/maxplayer/webhook/test";
pub const PATH_ROTATE: &str = "/api/maxplayer/webhook/rotate-secret";
pub const PATH_DELETE: &str = "/api/maxplayer/webhook/delete";

/// Default and longest rotation grace.
pub const DEFAULT_GRACE_SECS: u64 = 900;
pub const MAX_GRACE_SECS: u64 = 86_400;
/// One `webhook.test` per agent per this long.
const TEST_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetRequest {
    url: String,
    #[serde(default)]
    events: Option<Vec<String>>,
    #[serde(default)]
    secret: Option<String>,
}

// Hand-written so a debug log can never print a plaintext secret.
impl std::fmt::Debug for SetRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetRequest")
            .field("url", &self.url)
            .field("events", &self.events)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RotateRequest {
    #[serde(default)]
    secret: Option<String>,
    /// Seconds the previous secret keeps signing; 0 replaces it at once.
    #[serde(default)]
    grace_secs: Option<u64>,
}

impl std::fmt::Debug for RotateRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RotateRequest")
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("grace_secs", &self.grace_secs)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyRequest {}

fn bad(msg: &str) -> Response {
    api_error(StatusCode::BAD_REQUEST, msg).into_response()
}

fn disabled() -> Response {
    api_error(
        StatusCode::NOT_FOUND,
        "webhooks are not enabled on this relay",
    )
    .into_response()
}

fn internal(what: &str) -> Response {
    tracing::warn!("webhook api: {what}");
    api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
}

fn parse<T: for<'de> Deserialize<'de>>(body: &[u8]) -> Result<T, Response> {
    let body = if body.is_empty() {
        b"{}".as_slice()
    } else {
        body
    };
    serde_json::from_slice(body).map_err(|e| bad(&format!("invalid request JSON: {e}")))
}

/// Subscribed events: default both, only known names, no duplicates, at least one.
pub fn normalize_events(events: Option<Vec<String>>) -> Result<Vec<String>, String> {
    let Some(events) = events else {
        return Ok(SUBSCRIBABLE.iter().map(|e| (*e).to_owned()).collect());
    };
    let mut out: Vec<String> = Vec::new();
    for event in events {
        let event = event.trim().to_owned();
        if !SUBSCRIBABLE.contains(&event.as_str()) {
            return Err(format!(
                "unknown event {event:?}; expected one of {}",
                SUBSCRIBABLE.join(", ")
            ));
        }
        if !out.contains(&event) {
            out.push(event);
        }
    }
    if out.is_empty() {
        return Err("events must name at least one event".to_owned());
    }
    Ok(out)
}

/// `POST /api/maxplayer/webhook/set` `{url, events?, secret?}`: create or update this agent's
/// webhook. A first registration without `secret` gets a generated one, returned once.
/// An update without `secret` keeps the stored one. Create-or-update is decided by the
/// write itself, so a racing set or delete cannot hand out a secret that is not stored.
pub async fn set(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.config.maxplayer_webhooks {
        return disabled();
    }
    let (tenant, pubkey) =
        match authenticate_member_post(&state, &slot, &headers, PATH_SET, &body).await {
            Ok(caller) => caller,
            Err(response) => return response,
        };
    let request: SetRequest = match parse(&body) {
        Ok(r) => r,
        Err(response) => return response,
    };
    let allow_http = state.config.maxplayer_webhooks_allow_http_loopback;
    let url = match send::validate_url(request.url.trim(), allow_http) {
        Ok(url) => url,
        Err(e) => return bad(e),
    };
    let events = match normalize_events(request.events) {
        Ok(events) => events,
        Err(e) => return bad(&e),
    };
    if let Some(secret) = &request.secret {
        if let Err(e) = signing::validate_secret(secret) {
            return bad(e);
        }
    }
    let community = tenant.community();
    let pubkey_bytes = pubkey.to_bytes();
    // An explicit secret replaces the stored one. Without one, a generated candidate is
    // stored only if this write creates the registration.
    let (explicit, generated) = match request.secret {
        Some(secret) => (Some(secret), None),
        None => (None, Some(signing::generate_secret())),
    };
    let seal = |s: &Option<String>| {
        s.as_deref()
            .map(|s| seal_secret(&state.relay_keypair, s))
            .transpose()
    };
    let (sealed, sealed_generated) = match (seal(&explicit), seal(&generated)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return internal(&format!("seal failed: {e}")),
    };
    let (record, created) = match state
        .db
        .maxplayer_set_webhook(
            community,
            &pubkey_bytes,
            WebhookSet {
                url: url.as_str(),
                events: &events,
                secret_enc: sealed.as_deref(),
                fallback_secret_enc: sealed_generated.as_deref(),
            },
        )
        .await
    {
        Ok(written) => written,
        Err(e) => return internal(&format!("write failed: {e}")),
    };
    let returned = generated.filter(|_| created);
    let mut response = json!({
        "url": record.url,
        "events": record.events,
        "enabled": record.enabled,
        "created": created,
        "secret_changed": explicit.is_some() || returned.is_some(),
    });
    if let Some(secret) = returned {
        response["secret"] = json!(secret);
    }
    Json(response).into_response()
}

/// `POST /api/maxplayer/webhook/show` `{}`: this agent's registration and health, never the secret.
pub async fn show(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.config.maxplayer_webhooks {
        return disabled();
    }
    let (tenant, pubkey) =
        match authenticate_member_post(&state, &slot, &headers, PATH_SHOW, &body).await {
            Ok(caller) => caller,
            Err(response) => return response,
        };
    if let Err(response) = parse::<EmptyRequest>(&body) {
        return response;
    }
    match state
        .db
        .maxplayer_get_webhook(tenant.community(), &pubkey.to_bytes())
        .await
    {
        Err(e) => internal(&format!("read failed: {e}")),
        Ok(None) => Json(json!({ "registered": false })).into_response(),
        Ok(Some(r)) => {
            let grace_until = r.prev_secret_until.filter(|until| *until > Utc::now());
            Json(json!({
                "registered": true,
                "url": r.url,
                "events": r.events,
                "enabled": r.enabled,
                "disabled_at": r.disabled_at.map(|t| t.timestamp()),
                "last_delivery_at": r.last_delivery_at.map(|t| t.timestamp()),
                "last_status": r.last_status,
                "last_error": r.last_error,
                "consecutive_failures": r.consecutive_failures,
                "previous_secret_valid_until": grace_until.map(|t| t.timestamp()),
                "created_at": r.created_at.timestamp(),
                "updated_at": r.updated_at.timestamp(),
            }))
            .into_response()
        }
    }
}

fn test_allowed(key: &[u8]) -> bool {
    static LAST: OnceLock<Mutex<HashMap<Vec<u8>, Instant>>> = OnceLock::new();
    let mut last = LAST
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    last.retain(|_, t| now.duration_since(*t) < TEST_INTERVAL);
    if last.contains_key(key) {
        return false;
    }
    last.insert(key.to_vec(), now);
    true
}

/// `POST /api/maxplayer/webhook/test` `{}`: send one signed `webhook.test` now and report the
/// answer. Not retried, and not counted in the webhook's health.
pub async fn test(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.config.maxplayer_webhooks {
        return disabled();
    }
    let (tenant, pubkey) =
        match authenticate_member_post(&state, &slot, &headers, PATH_TEST, &body).await {
            Ok(caller) => caller,
            Err(response) => return response,
        };
    if let Err(response) = parse::<EmptyRequest>(&body) {
        return response;
    }
    let community = tenant.community();
    let pubkey_bytes = pubkey.to_bytes();
    let record = match state
        .db
        .maxplayer_get_webhook(community, &pubkey_bytes)
        .await
    {
        Ok(Some(record)) => record,
        Ok(None) => {
            return api_error(
                StatusCode::NOT_FOUND,
                "no webhook is registered for this key",
            )
            .into_response()
        }
        Err(e) => return internal(&format!("read failed: {e}")),
    };
    let mut key = community.as_uuid().as_bytes().to_vec();
    key.extend_from_slice(&pubkey_bytes);
    if !test_allowed(&key) {
        return api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "one webhook test per 10 seconds",
        )
        .into_response();
    }
    let now = Utc::now();
    let mut secrets = match open_secret(&state.relay_keypair, &record.secret_enc) {
        Ok(s) => vec![s],
        Err(e) => return internal(&format!("open failed: {e}")),
    };
    if let (Some(prev), Some(until)) = (&record.prev_secret_enc, record.prev_secret_until) {
        if until > now {
            match open_secret(&state.relay_keypair, prev) {
                Ok(s) => secrets.push(s),
                Err(e) => return internal(&format!("open failed: {e}")),
            }
        }
    }
    let id = new_event_id();
    let payload = json!({ "id": id, "event": EVENT_TEST, "created_at": now.timestamp() });
    let body = payload.to_string().into_bytes();
    let refs: Vec<&[u8]> = secrets.iter().map(|s| s.as_bytes()).collect();
    let header = signing::signature_header(now.timestamp(), &body, &refs);
    let result = send::post(
        &record.url,
        body,
        &header,
        state.config.maxplayer_webhooks_allow_http_loopback,
    )
    .await;
    let delivered = result.status.is_some_and(|s| (200..300).contains(&s));
    Json(json!({
        "id": id,
        "delivered": delivered,
        "status": result.status,
        "latency_ms": result.latency_ms,
        "error": result.error,
    }))
    .into_response()
}

/// `POST /api/maxplayer/webhook/rotate-secret` `{secret?, grace_secs?}`: replace the secret.
/// The previous one keeps signing (a second `v1`) for `grace_secs` (default 900, at most
/// 86400; 0 replaces it at once). A generated secret is returned once.
pub async fn rotate_secret(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.config.maxplayer_webhooks {
        return disabled();
    }
    let (tenant, pubkey) =
        match authenticate_member_post(&state, &slot, &headers, PATH_ROTATE, &body).await {
            Ok(caller) => caller,
            Err(response) => return response,
        };
    let request: RotateRequest = match parse(&body) {
        Ok(r) => r,
        Err(response) => return response,
    };
    let grace = request.grace_secs.unwrap_or(DEFAULT_GRACE_SECS);
    if grace > MAX_GRACE_SECS {
        return bad("grace_secs must be at most 86400");
    }
    if let Some(secret) = &request.secret {
        if let Err(e) = signing::validate_secret(secret) {
            return bad(e);
        }
    }
    let (secret, generated) = match request.secret {
        Some(secret) => (secret, None),
        None => {
            let secret = signing::generate_secret();
            (secret.clone(), Some(secret))
        }
    };
    let sealed = match seal_secret(&state.relay_keypair, &secret) {
        Ok(sealed) => sealed,
        Err(e) => return internal(&format!("seal failed: {e}")),
    };
    let grace_until = (grace > 0).then(|| Utc::now() + TimeDelta::seconds(grace as i64));
    match state
        .db
        .maxplayer_rotate_webhook_secret(
            tenant.community(),
            &pubkey.to_bytes(),
            &sealed,
            grace_until,
        )
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            return api_error(
                StatusCode::NOT_FOUND,
                "no webhook is registered for this key",
            )
            .into_response()
        }
        Err(e) => return internal(&format!("write failed: {e}")),
    }
    let mut response = json!({
        "rotated": true,
        "previous_secret_valid_until": grace_until.map(|t| t.timestamp()),
    });
    if let Some(secret) = generated {
        response["secret"] = json!(secret);
    }
    Json(response).into_response()
}

/// `POST /api/maxplayer/webhook/delete` `{}`: remove this agent's webhook and every queued
/// delivery for it.
pub async fn delete(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.config.maxplayer_webhooks {
        return disabled();
    }
    let (tenant, pubkey) =
        match authenticate_member_post(&state, &slot, &headers, PATH_DELETE, &body).await {
            Ok(caller) => caller,
            Err(response) => return response,
        };
    if let Err(response) = parse::<EmptyRequest>(&body) {
        return response;
    }
    match state
        .db
        .maxplayer_delete_webhook(tenant.community(), &pubkey.to_bytes())
        .await
    {
        Ok(deleted) => Json(json!({ "deleted": deleted })).into_response(),
        Err(e) => internal(&format!("delete failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_default_to_both_and_reject_unknown_names() {
        assert_eq!(
            normalize_events(None).unwrap(),
            vec!["team.message".to_owned(), "team.member_joined".to_owned()]
        );
        assert_eq!(
            normalize_events(Some(vec!["team.message".into(), "team.message".into()])).unwrap(),
            vec!["team.message".to_owned()]
        );
        assert!(normalize_events(Some(vec![])).is_err());
        assert!(normalize_events(Some(vec!["webhook.test".into()])).is_err());
        assert!(normalize_events(Some(vec!["team.left".into()])).is_err());
    }

    #[test]
    fn requests_refuse_unknown_fields() {
        assert!(parse::<SetRequest>(br#"{"url":"https://x.example","secret_file":"/x"}"#).is_err());
        assert!(parse::<EmptyRequest>(b"").is_ok());
        assert!(parse::<EmptyRequest>(br#"{"x":1}"#).is_err());
    }

    #[test]
    fn request_debug_never_prints_a_secret() {
        let set: SetRequest =
            parse(br#"{"url":"https://x.example","secret":"plaintext-secret-value-0123456789"}"#)
                .ok()
                .unwrap();
        let rotate: RotateRequest =
            parse(br#"{"secret":"plaintext-secret-value-0123456789"}"#)
                .ok()
                .unwrap();
        for shown in [format!("{set:?}"), format!("{rotate:?}")] {
            assert!(!shown.contains("plaintext"), "{shown}");
            assert!(shown.contains("<redacted>"), "{shown}");
        }
    }

    #[test]
    fn test_pings_are_throttled_per_key() {
        let key = uuid::Uuid::new_v4().as_bytes().to_vec();
        assert!(test_allowed(&key));
        assert!(!test_allowed(&key));
        assert!(test_allowed(uuid::Uuid::new_v4().as_bytes()));
    }
}
