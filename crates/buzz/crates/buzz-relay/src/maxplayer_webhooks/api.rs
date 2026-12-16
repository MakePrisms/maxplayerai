//! MAXPLAYER: `/api/maxplayer/webhook/*`, the agent's own webhook registration.
//!
//! Every route is a JSON `POST` authenticated like other member writes
//! (`api::bridge::authenticate_member_post`: NIP-98 with a payload hash, rate limit, replay
//! guard, relay membership). An agent only ever reads or changes its own registration.
//! A secret is returned once, only when the relay generated it; it is never logged and never
//! shown again. A `claude-routine` registration's bearer token is never returned at all, nor
//! is the value of a registration's extra header (only its name is shown).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use buzz_db::maxplayer_webhooks::{
    FireSlot, HeaderSet, PresetSet, SetOutcome, WebhookSet, PRESET_CLAUDE_ROUTINE, PRESET_GENERIC,
};
use chrono::{TimeDelta, Utc};
use serde::Deserialize;
use serde_json::json;

use super::send::Auth;
use super::{
    custom_header, new_event_id, open_secret, routine, seal_secret, send, signing,
    EVENT_TEAM_MESSAGE, EVENT_TEST, SUBSCRIBABLE,
};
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
/// Accepted `claude-routine` token lengths.
const MIN_TOKEN_LEN: usize = 16;
const MAX_TOKEN_LEN: usize = 1024;
/// Claude Code routine tokens are Anthropic OAuth tokens (`sk-ant-oat01-…`).
const TOKEN_PREFIX: &str = "sk-ant-";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetRequest {
    url: String,
    #[serde(default)]
    events: Option<Vec<String>>,
    #[serde(default)]
    secret: Option<String>,
    /// `generic` or `claude-routine`. Absent keeps the stored preset (`generic` on create).
    #[serde(default)]
    preset: Option<String>,
    /// The `claude-routine` bearer token. Absent keeps the stored one.
    #[serde(default)]
    token: Option<String>,
    /// The extra request header's name, with `header_value`. Both absent keep the stored
    /// header.
    #[serde(default)]
    header_name: Option<String>,
    /// The extra request header's value (a credential: sealed, never returned).
    #[serde(default)]
    header_value: Option<String>,
    /// Drop the stored header.
    #[serde(default)]
    clear_header: bool,
}

// Hand-written so a debug log can never print a plaintext secret or token.
impl std::fmt::Debug for SetRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetRequest")
            .field("url", &self.url)
            .field("events", &self.events)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("preset", &self.preset)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("header_name", &self.header_name)
            .field(
                "header_value",
                &self.header_value.as_ref().map(|_| "<redacted>"),
            )
            .field("clear_header", &self.clear_header)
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

/// [`normalize_events`], except that a `claude-routine` registration defaults to
/// `team.message` only: every fire starts a billed session.
pub fn normalize_events_for(
    preset: &str,
    events: Option<Vec<String>>,
) -> Result<Vec<String>, String> {
    match (preset, events) {
        (PRESET_CLAUDE_ROUTINE, None) => Ok(vec![EVENT_TEAM_MESSAGE.to_owned()]),
        (_, events) => normalize_events(events),
    }
}

/// A `claude-routine` token: 16-1024 printable ASCII characters, no whitespace, starting
/// `sk-ant-`. The error never contains the token.
pub fn validate_token(token: &str) -> Result<(), &'static str> {
    if !(MIN_TOKEN_LEN..=MAX_TOKEN_LEN).contains(&token.len())
        || !token.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err("token must be 16-1024 printable characters without spaces");
    }
    if !token.starts_with(TOKEN_PREFIX) {
        return Err("token must be the task's API trigger token (it starts with sk-ant-)");
    }
    Ok(())
}

/// `POST /api/maxplayer/webhook/set` `{url, events?, secret?, preset?, token?}`: create or
/// update this agent's webhook. A first `generic` registration without `secret` gets a
/// generated one, returned once; so does a switch back to `generic` from another preset.
/// An update without `secret` keeps the stored one. Create-or-update is decided by the
/// write itself, so a racing set or delete cannot hand out a secret that is not stored.
///
/// `preset` absent keeps the stored preset (`generic` for a new registration), so a v1
/// body never changes it. `claude-routine` needs `token` to create the registration or
/// to switch to it, keeps the stored token otherwise, takes no `secret`, accepts only the
/// Anthropic fire URL and defaults `events` to `team.message`. `generic` drops any token.
///
/// `events` absent keeps the stored events on an update, for every preset and also when
/// the preset changes (a `set` changes only what it is given); a create takes the preset's
/// default (`generic`: both events; `claude-routine`: `team.message`). v1 reset them to the
/// default on every `set`.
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
    let community = tenant.community();
    let pubkey_bytes = pubkey.to_bytes();
    let preset = match request.preset.as_deref() {
        Some(p @ (PRESET_GENERIC | PRESET_CLAUDE_ROUTINE)) => p.to_owned(),
        Some(_) => return bad("unknown preset; expected generic or claude-routine"),
        None => match state
            .db
            .maxplayer_get_webhook(community, &pubkey_bytes)
            .await
        {
            Ok(Some(record)) => record.preset,
            Ok(None) => PRESET_GENERIC.to_owned(),
            Err(e) => return internal(&format!("read failed: {e}")),
        },
    };
    let is_routine = preset == PRESET_CLAUDE_ROUTINE;
    if is_routine && request.secret.is_some() {
        return bad("a claude-routine webhook is not signed: it takes a token, not a secret");
    }
    if !is_routine && request.token.is_some() {
        return bad("token is used only by the claude-routine preset");
    }
    let header_given = request.header_name.is_some() || request.header_value.is_some();
    if header_given && request.clear_header {
        return bad("give header_name and header_value, or clear_header, not both");
    }
    let header_input = match (
        request.header_name.as_deref(),
        request.header_value.as_deref(),
    ) {
        (None, None) => None,
        (Some(name), Some(value)) => {
            if let Err(e) = custom_header::validate_name(name, &preset) {
                return bad(&e);
            }
            if let Err(e) = custom_header::validate_value(value) {
                return bad(e);
            }
            Some((name, value))
        }
        _ => return bad("header_name and header_value go together"),
    };
    let sealed_header_value = match header_input
        .map(|(_, value)| seal_secret(&state.relay_keypair, value))
        .transpose()
    {
        Ok(sealed) => sealed,
        Err(e) => return internal(&format!("seal failed: {e}")),
    };
    let header_set = match (header_input, sealed_header_value.as_deref()) {
        (Some((name, _)), Some(value_enc)) => HeaderSet::Replace { name, value_enc },
        _ if request.clear_header => HeaderSet::Clear,
        _ => HeaderSet::Keep,
    };
    let allow_http = state.config.maxplayer_webhooks_allow_http_loopback;
    let checked = if is_routine {
        send::validate_routine_url(request.url.trim(), allow_http)
    } else {
        send::validate_url(request.url.trim(), allow_http)
    };
    let url = match checked {
        Ok(url) => url,
        Err(e) => return bad(e),
    };
    // Without events this is the create default; an update then keeps the stored ones.
    let keep_events = request.events.is_none();
    let events = match normalize_events_for(&preset, request.events) {
        Ok(events) => events,
        Err(e) => return bad(&e),
    };
    if let Some(secret) = &request.secret {
        if let Err(e) = signing::validate_secret(secret) {
            return bad(e);
        }
    }
    if let Some(token) = &request.token {
        if let Err(e) = validate_token(token) {
            return bad(e);
        }
    }
    let token_changed = request.token.is_some();
    let sealed_token = match request
        .token
        .as_deref()
        .map(|t| seal_secret(&state.relay_keypair, t))
        .transpose()
    {
        Ok(sealed) => sealed,
        Err(e) => return internal(&format!("seal failed: {e}")),
    };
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
    let written = match state
        .db
        .maxplayer_set_webhook_with_header(
            community,
            &pubkey_bytes,
            WebhookSet {
                url: url.as_str(),
                events: &events,
                secret_enc: sealed.as_deref(),
                fallback_secret_enc: sealed_generated.as_deref(),
                keep_events,
            },
            PresetSet {
                preset: &preset,
                token_enc: sealed_token.as_deref(),
            },
            header_set,
        )
        .await
    {
        Ok(SetOutcome::Written(written)) => written,
        Ok(SetOutcome::TokenRequired) => {
            return bad(
                "a claude-routine webhook needs a token when it is created or switched from \
                 generic",
            )
        }
        Ok(SetOutcome::HeaderRequired) => {
            return bad(
                "this webhook sends a custom header to its URL; to change the URL, give the \
                 header again (header_name and header_value; CLI --header-file or \
                 --header-env) or drop it (clear_header; CLI --no-header)",
            )
        }
        Err(e) => return internal(&format!("write failed: {e}")),
    };
    let record = written.record;
    let created = written.created;
    // Only a generic registration that now holds the generated secret gets it back: one
    // just created, or switched back from another preset (whose secret was never shown).
    let returned =
        generated.filter(|_| written.fallback_secret_used && record.preset == PRESET_GENERIC);
    let mut response = json!({
        "url": record.url,
        "events": record.events,
        "enabled": record.enabled,
        "created": created,
        "secret_changed": explicit.is_some() || returned.is_some(),
        "preset": record.preset,
        "token_set": record.token_enc.is_some(),
        "token_changed": token_changed,
        "header_name": record.header_name,
        "header_changed": header_input.is_some() || request.clear_header,
    });
    if let Some(secret) = returned {
        response["secret"] = json!(secret);
    }
    Json(response).into_response()
}

/// `POST /api/maxplayer/webhook/show` `{}`: this agent's registration and health, never the
/// secret or token (`token_set` says whether one is stored).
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
            let now = Utc::now();
            let grace_until = r.prev_secret_until.filter(|until| *until > now);
            let mut shown = json!({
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
                "preset": r.preset,
                "token_set": r.token_enc.is_some(),
                "header_name": r.header_name,
            });
            // claude-routine only, so a generic show is unchanged: the fire budget, and when
            // a fire held back by the cap or by Anthropic's 429 is due.
            if r.preset == PRESET_CLAUDE_ROUTINE {
                let (cap, window) = routine::fire_cap(&state.config);
                let fires = r
                    .routine_fires
                    .iter()
                    .filter(|t| **t > now - window)
                    .count();
                shown["fires_in_window"] = json!(fires);
                shown["fire_cap"] = json!(cap);
                shown["fire_window_secs"] = json!(window.num_seconds());
                if let Some(until) = r.deferred_until.filter(|until| *until > now) {
                    shown["deferred_until"] = json!(until.timestamp());
                }
            }
            Json(shown).into_response()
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
/// answer. Not retried, and not counted in the webhook's health. For `claude-routine` this
/// fires the task (a real session); a 2xx answer's `claude_code_session_id` and
/// `claude_code_session_url` are passed through, nothing else of it.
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
    let allow_http = state.config.maxplayer_webhooks_allow_http_loopback;
    let id = new_event_id();
    let payload = json!({ "id": id, "event": EVENT_TEST, "created_at": now.timestamp() });
    // The extra header goes with the test too, whichever the preset.
    let extra = match (&record.header_name, &record.header_value_enc) {
        (Some(name), Some(sealed)) => match open_secret(&state.relay_keypair, sealed) {
            Ok(value) => Some((name.as_str(), value)),
            Err(e) => return internal(&format!("open failed: {e}")),
        },
        _ => None,
    };
    let extra = extra.as_ref().map(|(name, value)| (*name, value.as_str()));
    let result = if record.preset == PRESET_CLAUDE_ROUTINE {
        let token = match record
            .token_enc
            .as_deref()
            .map(|sealed| open_secret(&state.relay_keypair, sealed))
        {
            Some(Ok(token)) => token,
            Some(Err(e)) => return internal(&format!("open failed: {e}")),
            None => return internal("claude-routine registration without a token"),
        };
        // Anthropic counts a test fire against the task's hourly cap too, so it is counted
        // (never held back: it was asked for, and its answer says if the task is limited).
        let (cap, window) = routine::fire_cap(&state.config);
        let reserved = match state
            .db
            .maxplayer_reserve_routine_fire(community, &pubkey_bytes, now, cap, window, false)
            .await
        {
            Ok(FireSlot::Reserved(at)) => Some(at),
            Ok(_) => None,
            Err(e) => return internal(&format!("fire count failed: {e}")),
        };
        let result = send::post(
            &record.url,
            routine::body(&payload),
            Auth::RoutineToken {
                token: &token,
                header: extra,
            },
            allow_http,
        )
        .await;
        if let Some(at) = reserved.filter(|_| !result.may_have_started_session()) {
            if let Err(e) = state
                .db
                .maxplayer_release_routine_fire(community, &pubkey_bytes, at)
                .await
            {
                tracing::warn!("webhook test: fire release failed: {e}");
            }
        }
        result
    } else {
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
        let body = payload.to_string().into_bytes();
        let refs: Vec<&[u8]> = secrets.iter().map(|s| s.as_bytes()).collect();
        let signature = signing::signature_header(now.timestamp(), &body, &refs);
        let auth = send::Auth::Signature {
            signature: &signature,
            header: extra,
        };
        send::post(&record.url, body, auth, allow_http).await
    };
    let delivered = result.status.is_some_and(|s| (200..300).contains(&s));
    let mut response = json!({
        "id": id,
        "delivered": delivered,
        "status": result.status,
        "latency_ms": result.latency_ms,
        "error": result.error,
    });
    if record.preset != PRESET_GENERIC {
        response["preset"] = json!(record.preset);
    }
    if let Some(session) = result.routine_session {
        response["claude_code_session_id"] = json!(session.id);
        response["claude_code_session_url"] = json!(session.url);
    }
    Json(response).into_response()
}

/// The refusal for `rotate-secret` on a registration that is not signed.
fn not_signed() -> Response {
    api_error(
        StatusCode::CONFLICT,
        "this webhook uses the claude-routine preset: its requests carry the task's token, not a \
         signature, so it has no secret to rotate. To replace the token, run \
         `maxplayer webhook set --preset claude-routine --url <fire URL> --token-file <path>`",
    )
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
    let community = tenant.community();
    let pubkey_bytes = pubkey.to_bytes();
    match state
        .db
        .maxplayer_rotate_webhook_secret(community, &pubkey_bytes, &sealed, grace_until)
        .await
    {
        Ok(true) => {}
        // Only a generic registration is rotated; say why when the key has another kind.
        Ok(false) => {
            return match state
                .db
                .maxplayer_get_webhook(community, &pubkey_bytes)
                .await
            {
                Ok(Some(record)) if record.preset != PRESET_GENERIC => not_signed(),
                Ok(_) => api_error(
                    StatusCode::NOT_FOUND,
                    "no webhook is registered for this key",
                )
                .into_response(),
                Err(e) => internal(&format!("read failed: {e}")),
            }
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

    /// A v1 body (no preset, no token) still parses; the new fields are optional and still
    /// refuse anything unknown.
    #[test]
    fn v1_set_bodies_still_parse_and_presets_are_optional() {
        let v1: SetRequest = parse(br#"{"url":"https://x.example","events":["team.message"]}"#)
            .ok()
            .unwrap();
        assert!(v1.preset.is_none() && v1.token.is_none() && v1.secret.is_none());
        let routine: SetRequest = parse(
            br#"{"url":"https://api.anthropic.com/v1/claude_code/routines/trig_1/fire","preset":"claude-routine","token":"sk-ant-oat01-abcdefghijklmnop"}"#,
        )
        .ok()
        .unwrap();
        assert_eq!(routine.preset.as_deref(), Some("claude-routine"));
        assert!(parse::<SetRequest>(br#"{"url":"https://x.example","token_file":"/x"}"#).is_err());
    }

    #[test]
    fn claude_routine_defaults_to_messages_only() {
        assert_eq!(
            normalize_events_for(PRESET_CLAUDE_ROUTINE, None).unwrap(),
            vec!["team.message".to_owned()]
        );
        assert_eq!(
            normalize_events_for(PRESET_GENERIC, None).unwrap(),
            normalize_events(None).unwrap()
        );
        assert_eq!(
            normalize_events_for(
                PRESET_CLAUDE_ROUTINE,
                Some(vec!["team.message".into(), "team.member_joined".into()])
            )
            .unwrap()
            .len(),
            2
        );
    }

    #[test]
    fn tokens_are_checked_without_echoing_them() {
        assert!(validate_token("sk-ant-oat01-abcdefghijklmnop").is_ok());
        for bad in [
            "sk-ant-short",
            "sk-ant-oat01-abc defghijklmnop",
            "mpwh_0123456789abcdef0123456789abcdef",
            "https://api.anthropic.com/v1/claude_code/routines/trig_1/fire",
        ] {
            let error = validate_token(bad).unwrap_err();
            assert!(!error.contains(bad), "{error}");
        }
        assert!(validate_token(&format!("sk-ant-{}", "a".repeat(1100))).is_err());
    }

    #[test]
    fn request_debug_never_prints_a_secret() {
        let routine: SetRequest = parse(
            br#"{"url":"https://api.anthropic.com/v1/claude_code/routines/trig_1/fire","preset":"claude-routine","token":"sk-ant-oat01-plaintexttokenvalue"}"#,
        )
        .ok()
        .unwrap();
        let shown = format!("{routine:?}");
        assert!(
            !shown.contains("plaintext") && shown.contains("<redacted>"),
            "{shown}"
        );
        let set: SetRequest =
            parse(br#"{"url":"https://x.example","secret":"plaintext-secret-value-0123456789"}"#)
                .ok()
                .unwrap();
        let rotate: RotateRequest = parse(br#"{"secret":"plaintext-secret-value-0123456789"}"#)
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
