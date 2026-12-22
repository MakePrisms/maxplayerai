//! HTTP API under `/account/*`.
//!
//! | Method | Path                          | Auth    | Purpose                                   |
//! |--------|-------------------------------|---------|-------------------------------------------|
//! | POST   | /account/link/request         | NIP-98  | email a 6-digit code (spec §3 steps 3–4)  |
//! | POST   | /account/link/confirm         | NIP-98  | check the code, link the key, NIP-43 add  |
//! | GET    | /account/status               | NIP-98  | this key's link (for `account status`)    |
//! | POST   | /account/marketing            | NIP-98  | product news on/off (`account marketing`) |
//! | POST   | /account/webhooks/resend      | Svix    | bounces, complaints, unsubscribes         |
//! | GET    | /account/health               | none    | liveness + database ping                  |
//! | POST   | /account/team/invite          | NIP-98  | a member makes a team invite link         |
//! | POST   | /account/team/join            | NIP-98  | a linked key redeems a link (kind 9000)   |
//! | POST   | /account/team/revoke          | NIP-98  | a member revokes the team's live links    |
//! | POST   | /account/report               | NIP-98  | a linked key files a bug report           |
//! | GET    | /account/report/triage        | NIP-98  | triage key: reports after `?after=<id>`   |
//! | POST   | /account/report/triage/<id>   | NIP-98  | triage key: set a report's status         |
//!
//! NIP-98 `u` tags must be `<public_base_url><path>` exactly, query string included (only the
//! triage list takes one). Every error body is
//! `{"error": <stable code>, "message": <text>}` and never contains an email address.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, QueryRejection};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::TimeDelta;
use nostr::{Keys, PublicKey, Timestamp};
use serde::Deserialize;
use serde_json::json;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{info, warn};

use crate::AppState;
use crate::db::{self, ConfirmOutcome, LinkState};
use crate::email::{CodeEmail, WelcomeEmail};
use crate::legal::{self, Check, Doc};
use crate::nip98;
use crate::relay::KIND_PUT_USER;
use crate::report;
use crate::sync;
use crate::validate;
use crate::webhook;

pub const PATH_LINK_REQUEST: &str = "/account/link/request";
pub const PATH_LINK_CONFIRM: &str = "/account/link/confirm";
pub const PATH_STATUS: &str = "/account/status";
pub const PATH_MARKETING: &str = "/account/marketing";
pub const PATH_WEBHOOK: &str = "/account/webhooks/resend";
pub const PATH_HEALTH: &str = "/account/health";
pub const PATH_TEAM_INVITE: &str = "/account/team/invite";
pub const PATH_TEAM_JOIN: &str = "/account/team/join";
pub const PATH_TEAM_REVOKE: &str = "/account/team/revoke";
pub const PATH_REPORT: &str = "/account/report";
/// The triage list; `POST <this>/<report id>` sets a status.
pub const PATH_REPORT_TRIAGE: &str = "/account/report/triage";
const ROUTE_REPORT_STATUS: &str = "/account/report/triage/{id}";

/// Request bodies are a few hundred bytes; Resend webhooks a few KiB. A bug report may use all
/// of it: 64 KiB is also the report cap of docs/specs/maxplayer-report.md §3, and nginx's
/// `client_max_body_size 64k` in front of the service.
pub const MAX_BODY: usize = 64 * 1024;

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    retry_after: Option<i64>,
    extra: Option<serde_json::Value>,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retry_after: None,
            extra: None,
        }
    }
    fn bad(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }
    fn rate_limited(code: &'static str, retry_after: i64) -> Self {
        let mut e = Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            code,
            "too many requests, try again later",
        );
        e.retry_after = Some(retry_after.max(1));
        e
    }
    fn internal(err: anyhow::Error) -> Self {
        // The error chain can include SQL text but never row values; it is logged,
        // not returned.
        warn!(error = %format!("{err:#}"), "internal error");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "internal error",
        )
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self::internal(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({ "error": self.code, "message": self.message });
        if let (Some(serde_json::Value::Object(extra)), Some(obj)) =
            (self.extra, body.as_object_mut())
        {
            obj.extend(extra);
        }
        if let Some(r) = self.retry_after {
            body["retry_after_secs"] = json!(r);
        }
        let mut resp = (self.status, Json(body)).into_response();
        if let Some(v) = self
            .retry_after
            .and_then(|r| HeaderValue::from_str(&r.to_string()).ok())
        {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        resp
    }
}

type ApiResult = Result<Response, ApiError>;

/// The CORS layer for the browser-facing routes, or `None` when `cors_allowed_origins` is empty
/// (no CORS headers at all, and a preflight gets the same 405 as before). Listed origins only, no
/// credentials: the page authenticates with a NIP-98 `Authorization` header, never cookies.
/// Error answers pass through the same layer, so the page can read their JSON
/// (`retry_after_secs` replaces the unexposed `Retry-After`).
fn cors_layer(origins: &[String]) -> Option<CorsLayer> {
    if origins.is_empty() {
        return None;
    }
    let origins: Vec<HeaderValue> = origins
        .iter()
        .map(|o| HeaderValue::from_str(o).expect("validated in Config::validate"))
        .collect();
    Some(
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(origins))
            .allow_methods([Method::GET, Method::POST])
            .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
            .max_age(Duration::from_secs(CORS_MAX_AGE_SECS)),
    )
}

/// How long a browser may cache a preflight answer.
pub const CORS_MAX_AGE_SECS: u64 = 600;

pub fn router(state: Arc<AppState>) -> Router {
    // The four routes a browser page uses (link request, confirm, status, team join) get the CORS
    // layer; the operator, webhook and invite-management routes never answer a cross-origin page.
    let browser = Router::new()
        .route(PATH_LINK_REQUEST, post(link_request))
        .route(PATH_LINK_CONFIRM, post(link_confirm))
        .route(PATH_STATUS, get(status))
        .route(PATH_TEAM_JOIN, post(team_join));
    let browser = match cors_layer(&state.cfg.cors_allowed_origins) {
        Some(cors) => browser.layer(cors),
        None => browser,
    };
    Router::new()
        .merge(browser)
        .route(PATH_MARKETING, post(marketing))
        .route(PATH_WEBHOOK, post(resend_webhook))
        .route(PATH_HEALTH, get(health))
        .route(PATH_TEAM_INVITE, post(team_invite))
        .route(PATH_TEAM_REVOKE, post(team_revoke))
        .route(PATH_REPORT, post(file_report))
        .route(PATH_REPORT_TRIAGE, get(triage_reports))
        .route(ROUTE_REPORT_STATUS, post(triage_set_status))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(state)
}

/// Serve the API on `listener` (peer addresses are needed for per-IP limits).
pub async fn serve(
    listener: tokio::net::TcpListener,
    state: Arc<AppState>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
}

// ------------------------------------------------------------------ helpers

async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
    path: &str,
    method: &str,
    body: &[u8],
) -> Result<PublicKey, ApiError> {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let verified = nip98::verify(
        auth,
        &state.cfg.public_url(path),
        method,
        body,
        state.clock.unix(),
        state.cfg.limits.nip98_max_skew_secs as u64,
    )
    .map_err(|e| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            e.code(),
            "NIP-98 authorization failed",
        )
    })?;
    if !db::mark_nip98_seen(&state.db, &verified.event_id.to_hex(), state.now()).await? {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "replayed_auth",
            "NIP-98 event already used",
        ));
    }
    Ok(verified.pubkey)
}

fn client_ip(state: &AppState, headers: &HeaderMap, peer: SocketAddr) -> String {
    let real_ip = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<std::net::IpAddr>().ok());
    if let Some(ip) = real_ip.filter(|_| state.cfg.trust_x_real_ip) {
        return ip.to_string();
    }
    peer.ip().to_string()
}

/// Refuse when any bucket is at its hourly limit; otherwise count this request in
/// every bucket.
async fn rate_limit(
    state: &AppState,
    action: &'static str,
    buckets: &[(String, i32)],
    code: &'static str,
) -> Result<(), ApiError> {
    let hourly: Vec<(String, i32, TimeDelta)> = buckets
        .iter()
        .map(|(b, l)| (b.clone(), *l, TimeDelta::hours(1)))
        .collect();
    rate_limit_windows(state, action, &hourly, code).await
}

/// [`rate_limit`] with a rolling window per bucket (the same `rate_events` rows; cleanup keeps
/// them a day, so no window may be longer). `Retry-After` is the refusing bucket's window.
async fn rate_limit_windows(
    state: &AppState,
    action: &'static str,
    buckets: &[(String, i32, TimeDelta)],
    code: &'static str,
) -> Result<(), ApiError> {
    let now = state.now();
    for (bucket, limit, window) in buckets {
        if db::count_rate(&state.db, bucket, action, now - *window).await? >= i64::from(*limit) {
            info!(
                action,
                kind = bucket.split(':').next().unwrap_or(""),
                "rate limited"
            );
            return Err(ApiError::rate_limited(code, window.num_seconds()));
        }
    }
    let names: Vec<String> = buckets.iter().map(|(b, _, _)| b.clone()).collect();
    db::record_rate(&state.db, &names, action, now).await?;
    Ok(())
}

fn parse_json<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body)
        .map_err(|_| ApiError::bad("invalid_body", "request body is not the expected JSON"))
}

fn ok(status: StatusCode, body: serde_json::Value) -> ApiResult {
    Ok((status, Json(body)).into_response())
}

fn marketing_label(c: &Option<db::Consent>) -> &'static str {
    match c {
        Some(c) if c.unsubscribed_at.is_none() => "subscribed",
        Some(_) => "unsubscribed",
        None => "none",
    }
}

// ------------------------------------------------------------------ link: request

#[derive(Deserialize)]
struct LinkRequest {
    email: String,
    label: String,
    terms_version: String,
    privacy_version: String,
    /// Version of the CLI's product-news notice text that was shown (spec §8.1).
    #[serde(default)]
    notice_version: Option<String>,
}

async fn link_request(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let pubkey = authenticate(&state, &headers, PATH_LINK_REQUEST, "POST", &body).await?;
    let pk_hex = pubkey.to_hex();
    let req: LinkRequest = parse_json(&body)?;
    let email = validate::normalize_email(&req.email)
        .ok_or_else(|| ApiError::bad("invalid_email", "not a valid email address"))?;
    let label = validate::normalize_label(&req.label).ok_or_else(|| {
        ApiError::bad(
            "invalid_label",
            "label must be 1-64 letters, digits, spaces, '.', '_' or '-'",
        )
    })?;
    let legal = &state.cfg.legal;
    for (doc, version, code, message) in [
        (
            Doc::Terms,
            &req.terms_version,
            "unknown_terms_version",
            "terms version is not offered",
        ),
        (
            Doc::Privacy,
            &req.privacy_version,
            "unknown_privacy_version",
            "privacy version is not offered",
        ),
    ] {
        match legal::check(
            legal,
            &state.legal_versions,
            &state.db,
            doc,
            version,
            state.now(),
        )
        .await?
        {
            Check::Offered => {}
            Check::NotOffered => return Err(ApiError::bad(code, message)),
            Check::Unavailable => {
                let mut e = ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "legal_versions_unavailable",
                    "could not check this terms or privacy version, try again later",
                );
                e.retry_after = Some(legal.versions_refresh_secs.min(3600) as i64);
                return Err(e);
            }
        }
    }
    let notice_version = match req.notice_version {
        Some(v) if legal.marketing_notice_versions.contains(&v) => v,
        Some(_) => {
            return Err(ApiError::bad(
                "unknown_notice_version",
                "notice version is not offered",
            ));
        }
        None => legal.default_notice_version().to_string(),
    };

    // v1 has no "change email" (spec §4): a key already linked to another address
    // is refused. This only reveals the caller's OWN key state, never whether the
    // submitted email is registered.
    let existing = db::get_registration(&state.db, &pk_hex).await?;
    if existing.is_some_and(|reg| reg.email != email) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "key_linked_to_other_email",
            "this key is already linked to a different email; changing it is not supported",
        ));
    }

    let now = state.now();
    let limits = &state.cfg.limits;
    if let Some(last) = db::last_code_created(&state.db, &pk_hex).await? {
        let wait = (last + TimeDelta::seconds(limits.resend_cooldown_secs) - now).num_seconds();
        if wait > 0 {
            return Err(ApiError::rate_limited("resend_cooldown", wait));
        }
    }
    let ip = client_ip(&state, &headers, peer);
    rate_limit(
        &state,
        "send",
        &[
            (format!("ip:{ip}"), limits.sends_per_ip_per_hour),
            (format!("pk:{pk_hex}"), limits.sends_per_pubkey_per_hour),
            (
                format!("email:{}", validate::email_bucket(&email)),
                limits.sends_per_email_per_hour,
            ),
        ],
        "rate_limited",
    )
    .await?;

    let code = validate::generate_code();
    let hash = validate::code_hash(&state.pepper, &pk_hex, &code);
    let code_id = db::issue_code(
        &state.db,
        &db::NewCode {
            email: &email,
            code_hash: &hash,
            pubkey: &pk_hex,
            label: &label,
            terms_version: &req.terms_version,
            privacy_version: &req.privacy_version,
            notice_version: &notice_version,
            expires_at: now + TimeDelta::seconds(limits.code_ttl_secs),
        },
        now,
    )
    .await?;

    let terms_url = legal.terms_url_for(&req.terms_version);
    let privacy_url = legal.privacy_url_for(&req.privacy_version);
    let npub_short = validate::npub_short(&pubkey);
    let sent = state
        .email
        .send_code(
            &email,
            &CodeEmail {
                code: &code,
                agent_label: &label,
                npub_short: &npub_short,
                terms_url: &terms_url,
                privacy_url: &privacy_url,
            },
            &format!("maxplayer-code-{code_id}"),
        )
        .await;
    if let Err(e) = sent {
        // An unsent code must not be confirmable.
        db::revoke_code(&state.db, code_id, state.now()).await?;
        warn!(pubkey = %pk_hex, error = %e, "code email failed");
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "email_send_failed",
            "could not send the code email, try again later",
        ));
    }
    info!(pubkey = %pk_hex, code_id, "code email sent");
    ok(
        StatusCode::ACCEPTED,
        json!({
            "status": "code_sent",
            "expires_in_secs": limits.code_ttl_secs,
            "max_attempts": limits.max_attempts,
            "terms_url": terms_url,
            "privacy_url": privacy_url,
        }),
    )
}

// ------------------------------------------------------------------ link: confirm

#[derive(Deserialize)]
struct LinkConfirm {
    code: String,
    /// `human` or `agent`, as reported by the CLI (spec §5 `code_entered_by`).
    #[serde(default)]
    entered_by: Option<String>,
}

async fn link_confirm(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let pubkey = authenticate(&state, &headers, PATH_LINK_CONFIRM, "POST", &body).await?;
    let pk_hex = pubkey.to_hex();
    let req: LinkConfirm = parse_json(&body)?;
    // Without a report the weaker claim is recorded.
    let entered_by = match req.entered_by.as_deref() {
        None => "agent",
        Some("human") => "human",
        Some("agent") => "agent",
        Some(_) => {
            return Err(ApiError::bad(
                "invalid_entered_by",
                "entered_by must be human or agent",
            ));
        }
    };
    let ip = client_ip(&state, &headers, peer);
    let limits = &state.cfg.limits;
    rate_limit(
        &state,
        "confirm",
        &[
            (format!("ip:{ip}"), limits.confirms_per_ip_per_hour),
            (format!("pk:{pk_hex}"), limits.confirms_per_pubkey_per_hour),
        ],
        "rate_limited",
    )
    .await?;

    // A malformed code still counts as a wrong try.
    let code = validate::normalize_code(&req.code);
    let outcome = db::confirm_code(
        &state.db,
        &state.pepper,
        &pk_hex,
        code.as_deref(),
        entered_by,
        limits.max_attempts,
        state.now(),
    )
    .await?;
    match outcome {
        ConfirmOutcome::NoPendingCode => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "no_pending_code",
            "no code is waiting for this key; request a new one",
        )),
        ConfirmOutcome::Expired => Err(ApiError::new(
            StatusCode::GONE,
            "code_expired",
            "the code has expired; request a new one",
        )),
        ConfirmOutcome::Exhausted => Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            "too many wrong tries; request a new code",
        )),
        ConfirmOutcome::Wrong { attempts_left } => {
            let mut e = ApiError::bad("wrong_code", "that code is not right");
            e.extra = Some(json!({ "attempts_left": attempts_left }));
            Err(e)
        }
        ConfirmOutcome::ConflictingEmail => Err(ApiError::new(
            StatusCode::CONFLICT,
            "key_linked_to_other_email",
            "this key is already linked to a different email; changing it is not supported",
        )),
        ConfirmOutcome::Linked {
            registration,
            inserted,
            outbox_id,
            ..
        } => {
            info!(pubkey = %pk_hex, first_link = inserted, "key linked");
            let member = match sync::deliver(&state, outbox_id).await {
                Ok(true) => "added",
                Ok(false) => "pending",
                Err(e) => {
                    warn!(pubkey = %pk_hex, error = %format!("{e:#}"), "member add not delivered yet");
                    "pending"
                }
            };
            if inserted {
                let legal = &state.cfg.legal;
                let terms_url = legal.terms_url_for(&registration.terms_version);
                let privacy_url = legal.privacy_url_for(&registration.privacy_version);
                let welcome = WelcomeEmail {
                    agent_label: &registration.label,
                    terms_url: &terms_url,
                    privacy_url: &privacy_url,
                };
                if let Err(e) = state
                    .email
                    .send_welcome(
                        &registration.email,
                        &welcome,
                        &format!("maxplayer-welcome-{pk_hex}"),
                    )
                    .await
                {
                    // The link stands; the welcome email is informational.
                    warn!(pubkey = %pk_hex, error = %e, "welcome email failed");
                }
            }
            let consent = db::get_consent(&state.db, &registration.email).await?;
            ok(
                StatusCode::OK,
                json!({
                    "status": "linked",
                    "first_link": inserted,
                    "email": registration.email,
                    "label": registration.label,
                    "terms_version": registration.terms_version,
                    "privacy_version": registration.privacy_version,
                    "relay_member": member,
                    "marketing": marketing_label(&consent),
                }),
            )
        }
    }
}

// ------------------------------------------------------------------ status + marketing

async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> ApiResult {
    let pubkey = authenticate(&state, &headers, PATH_STATUS, "GET", b"").await?;
    let pk_hex = pubkey.to_hex();
    let Some(reg) = db::get_registration(&state.db, &pk_hex).await? else {
        return ok(StatusCode::OK, json!({ "registered": false }));
    };
    let consent = db::get_consent(&state.db, &reg.email).await?;
    let sync_state = db::member_sync_state(&state.db, &pk_hex).await?;
    ok(
        StatusCode::OK,
        json!({
            "registered": true,
            "email": reg.email,
            "label": reg.label,
            "terms_version": reg.terms_version,
            "privacy_version": reg.privacy_version,
            "accepted_at": reg.accepted_at.to_rfc3339(),
            "code_entered_by": reg.code_entered_by,
            "linked_at": reg.created_at.to_rfc3339(),
            "marketing": marketing_label(&consent),
            "relay_member": match sync_state { "done" => "added", "pending" => "pending", _ => "unknown" },
        }),
    )
}

#[derive(Deserialize)]
struct MarketingReq {
    enabled: bool,
    #[serde(default)]
    notice_version: Option<String>,
}

async fn marketing(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let pubkey = authenticate(&state, &headers, PATH_MARKETING, "POST", &body).await?;
    let req: MarketingReq = parse_json(&body)?;
    let Some(reg) = db::get_registration(&state.db, &pubkey.to_hex()).await? else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_registered",
            "this key is not linked; run `maxplayer account link`",
        ));
    };
    let legal = &state.cfg.legal;
    let notice = match req.notice_version {
        Some(v) if legal.marketing_notice_versions.contains(&v) => v,
        Some(_) => {
            return Err(ApiError::bad(
                "unknown_notice_version",
                "notice version is not offered",
            ));
        }
        None => legal.default_notice_version().to_string(),
    };
    let now = state.now();
    if req.enabled {
        db::marketing_on(&state.db, &reg.email, &notice, now).await?;
    } else {
        db::marketing_off(&state.db, &reg.email, "cli", &notice, now).await?;
    }
    let consent = db::get_consent(&state.db, &reg.email).await?;
    ok(
        StatusCode::OK,
        json!({ "marketing": marketing_label(&consent) }),
    )
}

// ------------------------------------------------------------------ team invite links
//
// docs/specs/maxplayer-team.md §12. The service never decides membership itself: the relay's
// signed member list (39002) of the team, read as the invite key, says who is in it.

/// The invite key and the relay pubkey (signer of member lists), or 503.
fn invite_setup(state: &AppState) -> Result<(&Keys, PublicKey), ApiError> {
    let relay = (state.cfg.relay.relay_pubkey.as_deref()).and_then(|p| PublicKey::parse(p).ok());
    match (state.invite.as_ref(), relay) {
        (Some(keys), Some(relay)) => Ok((keys, relay)),
        _ => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "invites_not_configured",
            "team invite links are not enabled on this service",
        )),
    }
}

async fn require_linked(state: &AppState, pk_hex: &str) -> Result<(), ApiError> {
    if db::get_registration(&state.db, pk_hex).await?.is_none() {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "not_registered",
            "this key is not linked; run `maxplayer account link` first",
        ));
    }
    Ok(())
}

fn channel_of(raw: &str) -> Result<String, ApiError> {
    validate::is_channel_id(raw)
        .then(|| raw.to_string())
        .ok_or_else(|| ApiError::bad("invalid_channel", "channel must be a lowercase UUID"))
}

fn not_member(what: &str) -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "not_team_member",
        format!("only a member of the team can {what} its invite links"),
    )
}

/// The team's members (hex) from the relay, read as the invite key.
async fn team_members(
    state: &AppState,
    invite: &Keys,
    relay: &PublicKey,
    channel: &str,
) -> Result<Vec<String>, ApiError> {
    let now = Timestamp::from(state.clock.unix());
    state
        .relay
        .fetch_team_members(invite, relay, channel, now)
        .await
        .map_err(|e| {
            warn!(%channel, error = %e, "team member list unreadable");
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "relay_unavailable",
                "could not read the team from the relay, try again",
            )
        })
}

#[derive(Deserialize)]
struct InviteReq {
    channel: String,
    #[serde(default)]
    expires_in_secs: Option<i64>,
}

/// The inviter's client has already added the invite key to the team (kind 9000, which the relay
/// accepts from members only); the member list then proves both are in it.
async fn team_invite(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let pubkey = authenticate(&state, &headers, PATH_TEAM_INVITE, "POST", &body).await?;
    let (invite, relay) = invite_setup(&state)?;
    let pk_hex = pubkey.to_hex();
    let req: InviteReq = parse_json(&body)?;
    let channel = channel_of(&req.channel)?;
    let teams = &state.cfg.teams;
    let ttl = req.expires_in_secs.unwrap_or(teams.link_ttl_secs);
    if !(60..=teams.max_link_ttl_secs).contains(&ttl) {
        return Err(ApiError::bad(
            "invalid_expiry",
            format!(
                "a link lasts between 60 seconds and {} seconds",
                teams.max_link_ttl_secs
            ),
        ));
    }
    require_linked(&state, &pk_hex).await?;
    rate_limit(
        &state,
        "team_invite",
        &[(
            format!("pk:{pk_hex}"),
            state.cfg.limits.invite_links_per_pubkey_per_hour,
        )],
        "rate_limited",
    )
    .await?;
    // Locked before the member list is read: a sweep or revoke that makes the invite key leave
    // this team either finished (the list shows it gone) or waits until this link is stored.
    let _team = state.lock_team(&channel).await;
    let members = team_members(&state, invite, &relay, &channel).await?;
    let now = state.now();
    if !members.contains(&invite.public_key().to_hex()) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "invite_key_not_in_team",
            "the invite key is not in this team yet; add it (kind 9000) and try again",
        ));
    }
    // The key is in the team: tracked even if this request is refused below, so the sweep makes
    // it leave once no link is live.
    db::track_invite_channel(&state.db, &channel, now).await?;
    if !members.contains(&pk_hex) {
        return Err(not_member("create"));
    }
    let token = validate::generate_token();
    let expires_at = now + TimeDelta::seconds(ttl);
    let hash = validate::token_hash(&token);
    db::insert_invite_link(&state.db, &hash, &channel, &pk_hex, expires_at, now).await?;
    info!(pubkey = %pk_hex, %channel, "team invite link created");
    ok(
        StatusCode::OK,
        json!({
            "link": format!("{}/{token}", teams.join_url.trim_end_matches('/')),
            "channel": channel,
            "expires_at": expires_at.to_rfc3339(),
            "expires_in_secs": ttl,
        }),
    )
}

#[derive(Deserialize)]
struct JoinReq {
    token: String,
}

/// Redeem a link: the joiner (signer) must be linked; the invite key adds it with a kind 9000.
async fn team_join(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let pubkey = authenticate(&state, &headers, PATH_TEAM_JOIN, "POST", &body).await?;
    let (invite, _) = invite_setup(&state)?;
    let pk_hex = pubkey.to_hex();
    let req: JoinReq = parse_json(&body)?;
    // Before the token is looked at, so an unlinked key learns nothing about it.
    require_linked(&state, &pk_hex).await?;
    // Every redeem is a relay write signed by the one shared invite key.
    rate_limit(
        &state,
        "team_join",
        &[(
            format!("pk:{pk_hex}"),
            state.cfg.limits.team_joins_per_pubkey_per_hour,
        )],
        "rate_limited",
    )
    .await?;
    let hash = validate::token_hash(req.token.trim());
    let channel = match db::invite_link_state(&state.db, &hash, state.now()).await? {
        LinkState::Live { channel } => channel,
        LinkState::Expired => {
            return Err(ApiError::new(
                StatusCode::GONE,
                "invite_expired",
                "this invite link has expired; ask a member for a new one",
            ));
        }
        LinkState::Revoked => {
            return Err(ApiError::new(
                StatusCode::GONE,
                "invite_revoked",
                "this invite link was revoked; ask a member for a new one",
            ));
        }
        LinkState::Unknown => {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "invalid_invite",
                "no such invite link; check that the whole link was copied",
            ));
        }
    };
    let now = Timestamp::from(state.clock.unix());
    if let Err(e) = state
        .relay
        .send_team_command(invite, KIND_PUT_USER, &channel, &pubkey, now)
        .await
    {
        warn!(pubkey = %pk_hex, %channel, error = %e, "invite add refused");
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "relay_refused",
            "the relay did not add this key to the team; try again or ask for a new link",
        ));
    }
    info!(pubkey = %pk_hex, %channel, "joined a team by invite link");
    ok(
        StatusCode::OK,
        json!({ "status": "joined", "channel": channel }),
    )
}

#[derive(Deserialize)]
struct RevokeReq {
    channel: String,
}

/// Revoke a team's live links (a member only), then the invite key leaves the team at once.
/// Fails closed: see the comment on the member list below.
async fn team_revoke(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let pubkey = authenticate(&state, &headers, PATH_TEAM_REVOKE, "POST", &body).await?;
    let (invite, relay) = invite_setup(&state)?;
    let pk_hex = pubkey.to_hex();
    let req: RevokeReq = parse_json(&body)?;
    let channel = channel_of(&req.channel)?;
    require_linked(&state, &pk_hex).await?;
    // Every revoke reads the member list as the one shared invite key.
    rate_limit(
        &state,
        "team_revoke",
        &[(
            format!("pk:{pk_hex}"),
            state.cfg.limits.team_revokes_per_pubkey_per_hour,
        )],
        "rate_limited",
    )
    .await?;
    let team = state.lock_team(&channel).await;
    let members = team_members(&state, invite, &relay, &channel).await?;
    // A readable list (the invite key is in the team) must name the caller: every live link
    // goes and the key leaves. An unreadable one (the key was removed, or the relay sent no
    // list) proves nothing: the caller may revoke only links it made itself, no 9001 is sent,
    // and anyone else gets the same 403.
    let revoked = if !members.contains(&invite.public_key().to_hex()) {
        let n = db::revoke_invite_links(&state.db, &channel, Some(&pk_hex), state.now()).await?;
        if n == 0 {
            return Err(not_member("revoke"));
        }
        n
    } else {
        if !members.contains(&pk_hex) {
            return Err(not_member("revoke"));
        }
        // Tracked even with no row (a link request refused after the key was added), so a
        // stranded key leaves now.
        db::track_invite_channel(&state.db, &channel, state.now()).await?;
        let n = db::revoke_invite_links(&state.db, &channel, None, state.now()).await?;
        if let Err(e) = sync::leave_if_idle_locked(&state, invite, &channel, &team).await {
            // The sweep retries.
            warn!(%channel, error = %format!("{e:#}"), "invite key leave after revoke failed");
        }
        n
    };
    info!(pubkey = %pk_hex, %channel, revoked, "team invite links revoked");
    ok(
        StatusCode::OK,
        json!({ "revoked": revoked, "channel": channel }),
    )
}

// ------------------------------------------------------------------ bug reports
//
// docs/specs/maxplayer-report.md §6. A linked key files; the keys in `[reports] triage_pubkeys`
// read and set statuses. Report text is untrusted input: it is stored and returned, never acted on.

fn reports_enabled(state: &AppState) -> Result<(), ApiError> {
    if state.cfg.reports.enabled {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "reports_disabled",
        "bug reports are not enabled on this service",
    ))
}

/// The signer must be one of `[reports] triage_pubkeys`.
fn require_triage(state: &AppState, pubkey: &PublicKey) -> Result<(), ApiError> {
    let keys = state.cfg.reports.triage_keys();
    if keys.is_empty() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "triage_not_configured",
            "no triage key is configured on this service",
        ));
    }
    if !keys.contains(pubkey) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "not_triage",
            "this key may not read or triage reports",
        ));
    }
    Ok(())
}

/// `POST /account/report`: validate (§3), rate limit, scrub (§4), store, answer `{id}`.
async fn file_report(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> ApiResult {
    reports_enabled(&state)?;
    // Over the body limit: a JSON answer the CLI can show, not axum's plain-text 413.
    let body = body.map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "report_too_large",
                format!("a report is at most {} KiB", MAX_BODY / 1024),
            )
        } else {
            ApiError::bad("invalid_body", "could not read the request body")
        }
    })?;
    let pubkey = authenticate(&state, &headers, PATH_REPORT, "POST", &body).await?;
    let pk_hex = pubkey.to_hex();
    // Only linked keys (§6): every report is tied to an account, so the limits bite.
    let Some(reg) = db::get_registration(&state.db, &pk_hex).await? else {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "not_linked",
            "this key is not linked; run `maxplayer account link` first",
        ));
    };
    // Validated before the limits, so a malformed body does not use up the reporter's quota.
    let mut payload = report::parse(&body).map_err(|e| match e {
        report::Invalid::Body => ApiError::bad(
            "invalid_body",
            format!(
                "request body is not a v1 report (unknown or missing field, or more than {} \
                 log_tail lines?)",
                report::MAX_LOG_TAIL_LINES
            ),
        ),
        report::Invalid::Version => ApiError::bad(
            "unsupported_report_version",
            format!(
                "only report version {} is accepted",
                report::PAYLOAD_VERSION
            ),
        ),
        report::Invalid::Summary => ApiError::bad(
            "invalid_summary",
            format!("summary must be 1-{} characters", report::MAX_SUMMARY_CHARS),
        ),
        report::Invalid::TooManyErrors => ApiError::bad(
            "too_many_errors",
            format!("a report carries at most {} errors", report::MAX_ERRORS),
        ),
    })?;
    let ip = client_ip(&state, &headers, peer);
    let limits = &state.cfg.limits;
    rate_limit_windows(
        &state,
        "report",
        &[
            (
                format!("ip:{ip}"),
                limits.reports_per_ip_per_hour,
                TimeDelta::hours(1),
            ),
            (
                format!("pk:{pk_hex}"),
                limits.reports_per_pubkey_per_hour,
                TimeDelta::hours(1),
            ),
            (
                format!("email:{}", validate::email_bucket(&reg.email)),
                limits.reports_per_email_per_day,
                TimeDelta::days(1),
            ),
        ],
        "rate_limited",
    )
    .await?;

    let hits = report::scrub(&mut payload);
    let fingerprint = report::fingerprint(&payload);
    let id = {
        let mut last = state.report_ids.lock().await;
        let now = state.now();
        let id = report::next_id(&mut last, now.timestamp_millis());
        db::insert_report(
            &state.db,
            &id,
            &pk_hex,
            &payload,
            fingerprint.as_deref(),
            now,
        )
        .await?;
        id
    };
    if !hits.is_empty() {
        // Kinds and counts only: the values are gone, and were secrets.
        warn!(report = %id, pubkey = %pk_hex, kinds = ?hits, "client_redaction_miss");
    }
    info!(report = %id, pubkey = %pk_hex, fingerprint = fingerprint.as_deref().unwrap_or("-"), "report filed");
    ok(StatusCode::CREATED, json!({ "id": id }))
}

/// Default and largest page of the triage list.
const TRIAGE_PAGE: i64 = 50;
const TRIAGE_PAGE_MAX: i64 = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TriageQuery {
    #[serde(default)]
    after: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

/// `GET /account/report/triage?after=<id>&limit=<n>`: reports filed after `after`, oldest first.
/// `next_after` is what to pass next time (the last id returned, or `after` when none was).
async fn triage_reports(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
    query: Result<Query<TriageQuery>, QueryRejection>,
) -> ApiResult {
    reports_enabled(&state)?;
    // NIP-98: the `u` tag is the full request URL, query included.
    let signed = match uri.query() {
        Some(q) => format!("{PATH_REPORT_TRIAGE}?{q}"),
        None => PATH_REPORT_TRIAGE.to_string(),
    };
    let pubkey = authenticate(&state, &headers, &signed, "GET", b"").await?;
    require_triage(&state, &pubkey)?;
    let bad_query = || {
        ApiError::bad(
            "invalid_query",
            format!("expected after=<report id> and limit=1-{TRIAGE_PAGE_MAX}"),
        )
    };
    let Query(q) = query.map_err(|_| bad_query())?;
    let after = q.after.filter(|a| !a.is_empty());
    if after.as_deref().is_some_and(|a| !report::is_report_id(a)) {
        return Err(bad_query());
    }
    let limit = q.limit.unwrap_or(TRIAGE_PAGE);
    if !(1..=TRIAGE_PAGE_MAX).contains(&limit) {
        return Err(bad_query());
    }
    let rows = db::reports_after(&state.db, after.as_deref(), limit).await?;
    let next_after = rows.last().map(|r| r.id.clone()).or(after);
    let reports: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.id,
                "created_at": r.created_at.to_rfc3339(),
                "status": r.status,
                "pubkey": r.pubkey,
                "fingerprint": r.fingerprint,
                "payload": r.payload,
            })
        })
        .collect();
    ok(
        StatusCode::OK,
        json!({ "reports": reports, "next_after": next_after }),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusReq {
    status: String,
}

/// `POST /account/report/triage/<id>` `{status}`: one of [`report::STATUSES`].
async fn triage_set_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    reports_enabled(&state)?;
    // The signed URL is the raw path; the id is its last segment.
    let pubkey = authenticate(&state, &headers, uri.path(), "POST", &body).await?;
    require_triage(&state, &pubkey)?;
    let id = uri.path().rsplit('/').next().unwrap_or_default();
    if !report::is_report_id(id) {
        return Err(ApiError::bad(
            "invalid_report_id",
            "a report id is rpt_ followed by 26 characters",
        ));
    }
    let req: StatusReq = parse_json(&body)?;
    if !report::STATUSES.contains(&req.status.as_str()) {
        return Err(ApiError::bad(
            "invalid_status",
            format!("status must be one of {}", report::STATUSES.join(", ")),
        ));
    }
    if !db::set_report_status(&state.db, id, &req.status).await? {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "report_not_found",
            "no report with this id (reports are kept 180 days)",
        ));
    }
    info!(report = %id, status = %req.status, by = %pubkey.to_hex(), "report status set");
    ok(StatusCode::OK, json!({ "id": id, "status": req.status }))
}

// ------------------------------------------------------------------ webhook + health

async fn resend_webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(secret) = state.webhook_secret.as_deref() else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "webhook_not_configured",
            "webhook secret not configured",
        ));
    };
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok());
    webhook::verify(
        secret,
        h("svix-id"),
        h("svix-timestamp"),
        h("svix-signature"),
        &body,
        state.now().timestamp(),
    )
    .map_err(|_| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "bad_webhook_signature",
            "webhook signature invalid",
        )
    })?;
    let id = h("svix-id").unwrap_or_default().to_string();
    let payload: serde_json::Value = parse_json(&body)?;
    let event_type = payload["type"]
        .as_str()
        .unwrap_or("unknown")
        .chars()
        .take(64)
        .collect::<String>();
    let now = state.now();
    if !db::mark_webhook_seen(&state.db, &id, &event_type, now).await? {
        return ok(StatusCode::OK, json!({ "status": "duplicate" }));
    }
    let at = payload["created_at"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&chrono::Utc))
        .unwrap_or(now);
    let notice = state.cfg.legal.default_notice_version().to_string();
    match webhook::classify(&payload) {
        webhook::Action::Bounce { emails } => {
            for e in &emails {
                db::record_bounce(&state.db, e, at, &event_type, &id, now).await?;
            }
            info!(count = emails.len(), "bounce recorded");
        }
        webhook::Action::Complaint { emails } => {
            for e in &emails {
                db::record_bounce(&state.db, e, at, &event_type, &id, now).await?;
                db::marketing_off(&state.db, e, "complaint", &notice, now).await?;
            }
            info!(count = emails.len(), "complaint recorded");
        }
        webhook::Action::Unsubscribed { email } => {
            db::marketing_off(&state.db, &email, "link", &notice, now).await?;
            info!("unsubscribe recorded");
        }
        webhook::Action::Ignore => {}
    }
    ok(StatusCode::OK, json!({ "status": "ok" }))
}

async fn health(State(state): State<Arc<AppState>>) -> ApiResult {
    sqlx::query("SELECT 1")
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    ok(StatusCode::OK, json!({ "ok": true }))
}
