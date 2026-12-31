//! MAXPLAYER: `/api/maxplayer/webhook/*`, the agent's own webhook registration.
//!
//! Every route is a JSON `POST` authenticated like other member writes
//! (`api::bridge::authenticate_member_post`: NIP-98 with a payload hash, rate limit, replay
//! guard, relay membership). An agent only ever reads or changes its own webhooks. Every
//! route takes an optional `name` (default `default`, the v1 registration), and `set` an
//! optional team filter (maxplayerai `docs/specs/webhooks-named-and-team-filter.md`).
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
    valid_webhook_name, Expect, FireSlot, HeaderSet, PresetSet, SetOutcome, TeamsChange,
    WebhookChange,
    WebhookRecord, DEFAULT_WEBHOOK_NAME, MAX_WEBHOOKS_PER_AGENT, MAX_WEBHOOK_TEAMS,
    PRESET_CLAUDE_ROUTINE, PRESET_GENERIC,
};
use chrono::{TimeDelta, Utc};
use serde::Deserialize;
use serde_json::json;

use super::send::Auth;
use super::{
    custom_header, new_event_id, open_secret, routine, seal_secret, send, signing, tag_webhook,
    DEFAULT_EVENTS, EVENT_TEAM_MESSAGE, EVENT_TEST, SUBSCRIBABLE,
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
pub const PATH_LIST: &str = "/api/maxplayer/webhook/list";

/// `teams: ["*"]` / `events: ["*"]`: widen to every team / every event.
pub const WILDCARD: &str = "*";

/// Default and longest rotation grace.
pub const DEFAULT_GRACE_SECS: u64 = 900;
pub const MAX_GRACE_SECS: u64 = 86_400;
/// One `webhook.test` per webhook per this long.
const TEST_INTERVAL: Duration = Duration::from_secs(10);
/// Accepted `claude-routine` token lengths.
const MIN_TOKEN_LEN: usize = 16;
const MAX_TOKEN_LEN: usize = 1024;
/// Claude Code routine tokens are Anthropic OAuth tokens (`sk-ant-oat01-…`).
const TOKEN_PREFIX: &str = "sk-ant-";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetRequest {
    /// Required to create a webhook; absent keeps the stored URL on an update.
    #[serde(default)]
    url: Option<String>,
    /// The webhook; absent means `default`.
    #[serde(default)]
    name: Option<String>,
    /// Team (channel) ids, or `["*"]` for every team. Absent (or null) keeps the stored
    /// filter; a create without it covers every team.
    #[serde(default)]
    teams: Option<Vec<String>>,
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
            .field("name", &self.name)
            .field("teams", &self.teams)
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
    name: Option<String>,
    #[serde(default)]
    secret: Option<String>,
    /// Seconds the previous secret keeps signing; 0 replaces it at once.
    #[serde(default)]
    grace_secs: Option<u64>,
}

impl std::fmt::Debug for RotateRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RotateRequest")
            .field("name", &self.name)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("grace_secs", &self.grace_secs)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyRequest {}

/// `show`, `test` and `delete`: which webhook (absent means `default`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NameRequest {
    #[serde(default)]
    name: Option<String>,
}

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

/// A request's webhook name: `default` when absent, else 1-32 of `[a-z0-9_-]` starting with
/// a letter or digit.
pub fn webhook_name(name: Option<&str>) -> Result<String, String> {
    match name {
        None => Ok(DEFAULT_WEBHOOK_NAME.to_owned()),
        Some(name) if valid_webhook_name(name) => Ok(name.to_owned()),
        Some(_) => Err(
            "name must be 1-32 characters of a-z, 0-9, _ and -, starting with a letter or digit"
                .to_owned(),
        ),
    }
}

/// A `set`'s team filter: absent keeps the stored one; `["*"]` is every team; otherwise
/// 1-50 team (channel) ids, deduplicated. `*` with anything else, an empty list or a
/// non-UUID entry is refused here, before the store.
pub fn parse_teams(teams: Option<Vec<String>>) -> Result<TeamsChange, String> {
    let Some(teams) = teams else {
        return Ok(TeamsChange::Keep);
    };
    if teams.iter().any(|t| t.trim() == WILDCARD) {
        return if teams.iter().all(|t| t.trim() == WILDCARD) {
            Ok(TeamsChange::All)
        } else {
            Err("teams: \"*\" (every team) cannot be combined with team ids".to_owned())
        };
    }
    let mut out: Vec<uuid::Uuid> = Vec::new();
    for team in &teams {
        let id = uuid::Uuid::parse_str(team.trim())
            .map_err(|_| "teams must be team (channel) ids, or [\"*\"] for every team".to_owned())?;
        if !out.contains(&id) {
            out.push(id);
        }
    }
    if out.is_empty() {
        return Err("teams must name at least one team, or [\"*\"] for every team".to_owned());
    }
    if out.len() > MAX_WEBHOOK_TEAMS {
        return Err(format!("a webhook can be limited to at most {MAX_WEBHOOK_TEAMS} teams"));
    }
    Ok(TeamsChange::Only(out))
}

/// Subscribed events: default [`DEFAULT_EVENTS`], only known names, no duplicates, at least one.
/// `["*"]` is every event this relay offers now, stored as that list (so, unlike a team
/// filter's `*`, it does not cover event types added later); `*` with a name is refused.
pub fn normalize_events(events: Option<Vec<String>>) -> Result<Vec<String>, String> {
    let owned = |names: &[&str]| names.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>();
    let Some(events) = events else {
        return Ok(owned(&DEFAULT_EVENTS));
    };
    if events.iter().any(|e| e.trim() == WILDCARD) {
        return if events.iter().all(|e| e.trim() == WILDCARD) {
            Ok(owned(&SUBSCRIBABLE))
        } else {
            Err("events: \"*\" (every event) cannot be combined with event names".to_owned())
        };
    }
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

/// `POST /api/maxplayer/webhook/set` `{url?, name?, teams?, events?, secret?, preset?, token?}`:
/// create the webhook `name` (default `default`) or change the fields given. A field left out
/// keeps its stored value on an update and takes its default on a create; `url` is required
/// only to create. At most [`MAX_WEBHOOKS_PER_AGENT`] per key (`409` beyond). `teams` limits the
/// webhook to those teams; `["*"]` widens it to every team (as a create without `teams`), and
/// `events: ["*"]` to every event.
///
/// A first `generic` registration without `secret` gets a generated one, returned once; so
/// does a switch back to `generic` from another preset. An update without `secret` keeps the
/// stored one. Create-or-update is decided under the store's per-agent lock, so a racing set
/// or delete cannot hand out a secret that is not stored.
///
/// `preset` absent keeps the stored preset (`generic` for a new webhook), so a v1 body never
/// changes it. `claude-routine` needs `token` to create the webhook or to switch to it, keeps
/// the stored token otherwise, takes no `secret`, accepts only the Anthropic fire URL and
/// defaults `events` to `team.message`. `generic` drops any token. `events` absent keeps the
/// stored events on an update, for every preset and also when the preset changes; v1 reset
/// them to the default on every `set`.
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
    let name = match webhook_name(request.name.as_deref()) {
        Ok(name) => name,
        Err(e) => return bad(&e),
    };
    let teams = match parse_teams(request.teams) {
        Ok(teams) => teams,
        Err(e) => return bad(&e),
    };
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
            if let Err(e) = custom_header::validate_value(value) {
                return bad(e);
            }
            Some((name, value))
        }
        _ => return bad("header_name and header_value go together"),
    };
    let community = tenant.community();
    let pubkey_bytes = pubkey.to_bytes();
    // The URL is checked against the effective preset from a read made before the store's
    // lock; the store refuses a write whose row changed since (Stale), and it is redone.
    let mut attempt = 0;
    let (outcome, explicit, generated, token_changed) = loop {
        attempt += 1;
        let stored = match state
            .db
            .maxplayer_get_named_webhook(community, &pubkey_bytes, &name)
            .await
        {
            Ok(stored) => stored,
            Err(e) => return internal(&format!("read failed: {e}")),
        };
        let preset = match request.preset.as_deref() {
            Some(p @ (PRESET_GENERIC | PRESET_CLAUDE_ROUTINE)) => p.to_owned(),
            Some(_) => return bad("unknown preset; expected generic or claude-routine"),
            None => stored
                .as_ref()
                .map_or_else(|| PRESET_GENERIC.to_owned(), |r| r.preset.clone()),
        };
        let is_routine = preset == PRESET_CLAUDE_ROUTINE;
        if is_routine && request.secret.is_some() {
            return bad("a claude-routine webhook is not signed: it takes a token, not a secret");
        }
        if !is_routine && request.token.is_some() {
            return bad("token is used only by the claude-routine preset");
        }
        // The header name's rules depend on the effective preset.
        if let Some((name, _)) = header_input {
            if let Err(e) = custom_header::validate_name(name, &preset) {
                return bad(&e);
            }
        }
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
        let check = |url: &str| {
            if is_routine {
                send::validate_routine_url(url, allow_http)
            } else {
                send::validate_url(url, allow_http)
            }
        };
        // A URL left out keeps the stored one, which must still fit the (possibly new) preset.
        let url = match (request.url.as_deref(), &stored) {
            (Some(url), _) => match check(url.trim()) {
                Ok(url) => Some(url.to_string()),
                Err(e) => return bad(e),
            },
            (None, Some(record)) => {
                if let Err(e) = check(&record.url) {
                    return bad(&format!("{e}: give the url for this preset"));
                }
                None
            }
            (None, None) => return bad("url is required to create a webhook"),
        };
        // Without events this is the create default; an update then keeps the stored ones.
        let keep_events = request.events.is_none();
        let events = match normalize_events_for(&preset, request.events.clone()) {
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
        let (explicit, generated) = match request.secret.clone() {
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
        let outcome = state
            .db
            .maxplayer_set_named_webhook(
                community,
                &pubkey_bytes,
                WebhookChange {
                    name: &name,
                    url: url.as_deref(),
                    events: &events,
                    keep_events,
                    teams: teams.clone(),
                    secret_enc: sealed.as_deref(),
                    fallback_secret_enc: sealed_generated.as_deref(),
                    expect: match &stored {
                        Some(record) => Expect::Stored {
                            preset: &record.preset,
                            url: &record.url,
                        },
                        None => Expect::Absent,
                    },
                    header: header_set,
                },
                PresetSet {
                    preset: &preset,
                    token_enc: sealed_token.as_deref(),
                },
            )
            .await;
        if matches!(outcome, Ok(SetOutcome::Stale)) && attempt < 3 {
            continue;
        }
        break (outcome, explicit, generated, token_changed);
    };
    let written = match outcome {
        Ok(SetOutcome::Written(written)) => written,
        Ok(SetOutcome::TokenRequired) => {
            return bad(
                "a claude-routine webhook needs a token when it is created or switched from \
                 generic",
            )
        }
        Ok(SetOutcome::UrlRequired) => return bad("url is required to create a webhook"),
        Ok(SetOutcome::HeaderRequired) => {
            return bad(
                "this webhook sends a custom header to its URL; to change the URL, give the \
                 header again (header_name and header_value; CLI --header-file or \
                 --header-env) or drop it (clear_header; CLI --no-header)",
            )
        }
        Ok(SetOutcome::Stale) => {
            return api_error(
                StatusCode::CONFLICT,
                "the webhook changed while this request was handled; try again",
            )
            .into_response()
        }
        Ok(SetOutcome::LimitReached) => {
            return api_error(
                StatusCode::CONFLICT,
                &format!("at most {MAX_WEBHOOKS_PER_AGENT} webhooks per key; delete one first"),
            )
            .into_response()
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
        "name": record.name,
        "url": record.url,
        "events": record.events,
        "teams": teams_json(&record),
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

/// A record's team filter on the wire: `null` for every team, else the channel ids.
fn teams_json(record: &WebhookRecord) -> serde_json::Value {
    json!(record
        .teams
        .as_ref()
        .map(|teams| teams.iter().map(|t| t.to_string()).collect::<Vec<_>>()))
}

/// One webhook's `show` object (also each entry of `list`): registration and health,
/// never the secret or token.
fn shown(state: &AppState, r: &WebhookRecord) -> serde_json::Value {
    let now = Utc::now();
    let grace_until = r.prev_secret_until.filter(|until| *until > now);
    let mut shown = json!({
        "registered": true,
        "name": r.name,
        "url": r.url,
        "events": r.events,
        "teams": teams_json(r),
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
    shown
}

/// `POST /api/maxplayer/webhook/show` `{name?}`: one webhook's registration and health, never the
/// secret or token (`token_set` says whether one is stored). Without `name` it shows `default`
/// (`{"registered": false}` when there is none) and, when the key has others,
/// `other_webhooks` with their names.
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
    let request: NameRequest = match parse(&body) {
        Ok(r) => r,
        Err(response) => return response,
    };
    let name = match webhook_name(request.name.as_deref()) {
        Ok(name) => name,
        Err(e) => return bad(&e),
    };
    let community = tenant.community();
    let pubkey_bytes = pubkey.to_bytes();
    let mut response = match state
        .db
        .maxplayer_get_named_webhook(community, &pubkey_bytes, &name)
        .await
    {
        Err(e) => return internal(&format!("read failed: {e}")),
        Ok(None) => json!({ "registered": false }),
        Ok(Some(record)) => shown(&state, &record),
    };
    if request.name.is_none() {
        let others: Vec<String> = match state
            .db
            .maxplayer_list_webhooks(community, &pubkey_bytes)
            .await
        {
            Ok(all) => all
                .into_iter()
                .map(|r| r.name)
                .filter(|n| n != DEFAULT_WEBHOOK_NAME)
                .collect(),
            Err(e) => return internal(&format!("read failed: {e}")),
        };
        if !others.is_empty() {
            response["other_webhooks"] = json!(others);
        }
    }
    Json(response).into_response()
}

/// `POST /api/maxplayer/webhook/list` `{}`: every webhook of this key, sorted by name, each
/// as `show` gives it: `{"webhooks": [...]}`.
pub async fn list(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.config.maxplayer_webhooks {
        return disabled();
    }
    let (tenant, pubkey) =
        match authenticate_member_post(&state, &slot, &headers, PATH_LIST, &body).await {
            Ok(caller) => caller,
            Err(response) => return response,
        };
    if let Err(response) = parse::<EmptyRequest>(&body) {
        return response;
    }
    match state
        .db
        .maxplayer_list_webhooks(tenant.community(), &pubkey.to_bytes())
        .await
    {
        Err(e) => internal(&format!("read failed: {e}")),
        Ok(all) => {
            let webhooks: Vec<serde_json::Value> = all.iter().map(|r| shown(&state, r)).collect();
            Json(json!({ "webhooks": webhooks })).into_response()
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

/// The `test_allowed` key of one webhook: (community, agent, name).
fn test_key(community: &uuid::Uuid, pubkey: &[u8], name: &str) -> Vec<u8> {
    let mut key = community.as_bytes().to_vec();
    key.extend_from_slice(pubkey);
    key.extend_from_slice(name.as_bytes());
    key
}

/// `POST /api/maxplayer/webhook/test` `{name?}`: send one signed `webhook.test` to that webhook now
/// and report the answer. Not retried, and not counted in the webhook's health. A named
/// webhook's test carries `"webhook": "<name>"` like its pings. For `claude-routine` this fires
/// the task (a real session); a 2xx answer's `claude_code_session_id` and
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
    let request: NameRequest = match parse(&body) {
        Ok(r) => r,
        Err(response) => return response,
    };
    let name = match webhook_name(request.name.as_deref()) {
        Ok(name) => name,
        Err(e) => return bad(&e),
    };
    let community = tenant.community();
    let pubkey_bytes = pubkey.to_bytes();
    let record = match state
        .db
        .maxplayer_get_named_webhook(community, &pubkey_bytes, &name)
        .await
    {
        Ok(Some(record)) => record,
        Ok(None) => return no_webhook(&name),
        Err(e) => return internal(&format!("read failed: {e}")),
    };
    if !test_allowed(&test_key(community.as_uuid(), &pubkey_bytes, &name)) {
        return api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "one webhook test per 10 seconds",
        )
        .into_response();
    }
    let now = Utc::now();
    let allow_http = state.config.maxplayer_webhooks_allow_http_loopback;
    let id = new_event_id();
    let mut payload = json!({ "id": id, "event": EVENT_TEST, "created_at": now.timestamp() });
    tag_webhook(&mut payload, &name);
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
            .maxplayer_reserve_routine_fire(
                community,
                &pubkey_bytes,
                &name,
                now,
                cap,
                window,
                false,
            )
            .await
        {
            Ok(FireSlot::Reserved(at)) => Some(at),
            Ok(_) => None,
            Err(e) => return internal(&format!("fire count failed: {e}")),
        };
        let result = send::post(
            &record.url,
            routine::body(&payload, false),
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
                .maxplayer_release_routine_fire(community, &pubkey_bytes, &name, at)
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
    if name != DEFAULT_WEBHOOK_NAME {
        response["name"] = json!(name);
    }
    if record.preset != PRESET_GENERIC {
        response["preset"] = json!(record.preset);
    }
    if let Some(session) = result.routine_session {
        response["claude_code_session_id"] = json!(session.id);
        response["claude_code_session_url"] = json!(session.url);
    }
    Json(response).into_response()
}

/// `404` for a webhook name the key does not have (v1's text for `default`).
fn no_webhook(name: &str) -> Response {
    let message = if name == DEFAULT_WEBHOOK_NAME {
        "no webhook is registered for this key".to_owned()
    } else {
        format!("this key has no webhook named {name}")
    };
    api_error(StatusCode::NOT_FOUND, &message).into_response()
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

/// `POST /api/maxplayer/webhook/rotate-secret` `{name?, secret?, grace_secs?}`: replace that
/// webhook's secret. The previous one keeps signing (a second `v1`) for `grace_secs` (default
/// 900, at most 86400; 0 replaces it at once). A generated secret is returned once.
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
    let name = match webhook_name(request.name.as_deref()) {
        Ok(name) => name,
        Err(e) => return bad(&e),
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
        .maxplayer_rotate_named_webhook_secret(
            community,
            &pubkey_bytes,
            &name,
            &sealed,
            grace_until,
        )
        .await
    {
        Ok(true) => {}
        // Only a generic registration is rotated; say why when the name has another kind.
        Ok(false) => {
            return match state
                .db
                .maxplayer_get_named_webhook(community, &pubkey_bytes, &name)
                .await
            {
                Ok(Some(record)) if record.preset != PRESET_GENERIC => not_signed(),
                Ok(_) => no_webhook(&name),
                Err(e) => internal(&format!("read failed: {e}")),
            }
        }
        Err(e) => return internal(&format!("write failed: {e}")),
    }
    let mut response = json!({
        "rotated": true,
        "previous_secret_valid_until": grace_until.map(|t| t.timestamp()),
    });
    if name != DEFAULT_WEBHOOK_NAME {
        response["name"] = json!(name);
    }
    if let Some(secret) = generated {
        response["secret"] = json!(secret);
    }
    Json(response).into_response()
}

/// `POST /api/maxplayer/webhook/delete` `{name?}`: remove that webhook and every queued delivery
/// for it. Without `name` only `default` goes, so a v1 client cannot remove named webhooks.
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
    let request: NameRequest = match parse(&body) {
        Ok(r) => r,
        Err(response) => return response,
    };
    let name = match webhook_name(request.name.as_deref()) {
        Ok(name) => name,
        Err(e) => return bad(&e),
    };
    match state
        .db
        .maxplayer_delete_named_webhook(tenant.community(), &pubkey.to_bytes(), &name)
        .await
    {
        Ok(deleted) => {
            let mut response = json!({ "deleted": deleted });
            if name != DEFAULT_WEBHOOK_NAME {
                response["name"] = json!(name);
            }
            Json(response).into_response()
        }
        Err(e) => internal(&format!("delete failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_default_to_the_team_events_and_reject_unknown_names() {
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
        assert_eq!(
            normalize_events(Some(vec!["job.failed".into(), "job.settled".into()])).unwrap(),
            vec!["job.failed".to_owned(), "job.settled".to_owned()]
        );
    }

    #[test]
    fn names_teams_and_wildcards() {
        assert_eq!(webhook_name(None).unwrap(), "default");
        assert_eq!(webhook_name(Some("austria-2")).unwrap(), "austria-2");
        for bad in ["", "-x", "Austria", "a b", &"a".repeat(33)] {
            assert!(webhook_name(Some(bad)).is_err(), "{bad:?}");
        }
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        assert!(matches!(parse_teams(None), Ok(TeamsChange::Keep)));
        assert!(matches!(parse_teams(Some(vec!["*".into()])), Ok(TeamsChange::All)));
        match parse_teams(Some(vec![a.to_string(), b.to_string(), a.to_string()])) {
            Ok(TeamsChange::Only(teams)) => assert_eq!(teams, vec![a, b]),
            other => panic!("{other:?}"),
        }
        assert!(parse_teams(Some(vec![])).is_err());
        assert!(parse_teams(Some(vec!["*".into(), a.to_string()])).is_err());
        assert!(parse_teams(Some(vec!["austria".into()])).is_err());
        let many: Vec<String> = (0..=MAX_WEBHOOK_TEAMS)
            .map(|_| uuid::Uuid::new_v4().to_string())
            .collect();
        assert!(parse_teams(Some(many)).is_err());
        assert_eq!(
            normalize_events(Some(vec!["*".into()])).unwrap(),
            SUBSCRIBABLE.map(str::to_owned)
        );
        assert!(normalize_events(Some(vec!["*".into(), "team.message".into()])).is_err());
    }

    /// A named, url-less update body parses; `teams: null` is absent (keep).
    #[test]
    fn named_set_bodies_parse() {
        let update: SetRequest = parse(br#"{"name":"austria","teams":null}"#).ok().unwrap();
        assert!(update.url.is_none() && update.teams.is_none());
        assert_eq!(update.name.as_deref(), Some("austria"));
        let create: SetRequest =
            parse(br#"{"url":"https://x.example","name":"b","teams":["*"]}"#).ok().unwrap();
        assert_eq!(create.teams, Some(vec!["*".to_owned()]));
        assert!(parse::<NameRequest>(br#"{"name":"b"}"#).is_ok());
        assert!(parse::<NameRequest>(br#"{"name":"b","url":"x"}"#).is_err());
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
