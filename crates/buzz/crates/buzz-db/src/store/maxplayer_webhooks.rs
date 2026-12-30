//! MAXPLAYER: outgoing agent webhooks (maxplayerai `docs/specs/outgoing-webhooks.md`).
//!
//! Up to [`MAX_WEBHOOKS_PER_AGENT`] named registrations per (community, agent pubkey) in
//! `maxplayer_agent_webhooks` (`docs/specs/webhooks-named-and-team-filter.md`; the v1
//! registration is named [`DEFAULT_WEBHOOK_NAME`]), and a durable delivery outbox in
//! `maxplayer_webhook_outbox`. Every write goes through
//! community admission. Secrets (and a `claude-routine` registration's bearer token) are
//! stored only as the relay's NIP-44 ciphertext; this module never sees plaintext.

use buzz_core::CommunityId;
use chrono::{DateTime, DurationRound as _, TimeDelta, Utc};
use serde_json::Value;
use sqlx::{PgPool, Row as _};
use uuid::Uuid;

use crate::error::Result;
use crate::Db;
use buzz_datastore_tracing::datastore_span;

/// Consecutive failures after which a webhook is disabled, once they span
/// [`BREAKER_SPAN_SECS`].
pub const BREAKER_FAILURES: i32 = 20;
/// How long the failures must span before the breaker opens.
pub const BREAKER_SPAN_SECS: i64 = 24 * 3600;
/// Delivered and failed outbox rows are kept this long, then pruned.
pub const OUTBOX_RETENTION_SECS: i64 = 24 * 3600;
/// Most rows one pruning statement deletes.
pub const PRUNE_BATCH: i64 = 1000;
/// Most queued (pending or sending) deliveries per webhook; further pings for it are dropped
/// until its queue drains. A `team.message` that folds into a queued ping is still taken.
pub const MAX_QUEUED_PER_WEBHOOK: i64 = 200;
/// The name of a registration made without one: the v1 registration.
pub const DEFAULT_WEBHOOK_NAME: &str = "default";
/// Most webhooks one agent may register in a community.
pub const MAX_WEBHOOKS_PER_AGENT: i64 = 5;
/// Most teams one webhook may be limited to.
pub const MAX_WEBHOOK_TEAMS: usize = 50;

/// Whether `name` is a valid webhook name: 1-32 of `[a-z0-9_-]`, starting with a letter or
/// digit (the migration's CHECK).
pub fn valid_webhook_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}
/// The v1 preset: a signed JSON ping to any https URL.
pub const PRESET_GENERIC: &str = "generic";
/// A Claude Code cloud scheduled task's API trigger, fired with a bearer token.
pub const PRESET_CLAUDE_ROUTINE: &str = "claude-routine";

/// A stored registration. `secret_enc` / `prev_secret_enc` are ciphertext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookRecord {
    /// Agent pubkey (32 bytes).
    pub pubkey: Vec<u8>,
    /// The webhook's name; [`DEFAULT_WEBHOOK_NAME`] for the v1 registration.
    pub name: String,
    /// The teams (channel ids) it is limited to; `None` means every team the agent is in.
    pub teams: Option<Vec<Uuid>>,
    /// Delivery URL.
    pub url: String,
    /// Subscribed event names.
    pub events: Vec<String>,
    /// Current signing secret, sealed.
    pub secret_enc: String,
    /// Previous secret, sealed, valid until prev_secret_until.
    pub prev_secret_enc: Option<String>,
    /// End of the rotation grace window.
    pub prev_secret_until: Option<DateTime<Utc>>,
    /// False once the circuit breaker opened.
    pub enabled: bool,
    /// When the breaker opened.
    pub disabled_at: Option<DateTime<Utc>>,
    /// Last attempt time.
    pub last_delivery_at: Option<DateTime<Utc>>,
    /// Last HTTP status, if any.
    pub last_status: Option<i32>,
    /// Last failure reason.
    pub last_error: Option<String>,
    /// Failures since the last success.
    pub consecutive_failures: i32,
    /// Bumped on every change; stale deliveries are dropped.
    pub generation: i64,
    /// Creation time.
    pub created_at: DateTime<Utc>,
    /// Last change time.
    pub updated_at: DateTime<Utc>,
    /// [`PRESET_GENERIC`] or [`PRESET_CLAUDE_ROUTINE`].
    pub preset: String,
    /// The sealed bearer token of a `claude-routine` registration; `None` for `generic`.
    pub token_enc: Option<String>,
    /// `claude-routine`: fires of the last [`reserve_routine_fire`] window that may have
    /// started a session, oldest first (older entries are trimmed on the next reservation).
    pub routine_fires: Vec<DateTime<Utc>>,
    /// `claude-routine`: a fire waiting on the hourly cap or on Anthropic's `429` is due then;
    /// no fire goes out before it. Cleared by the next delivered fire.
    pub deferred_until: Option<DateTime<Utc>>,
    /// The name of the extra request header, in plain text.
    pub header_name: Option<String>,
    /// That header's value, sealed. Set exactly when `header_name` is.
    pub header_value_enc: Option<String>,
}

/// What a `set` does to the registration's extra request header (maxplayerai
/// `docs/specs/webhook-custom-header.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderSet<'a> {
    /// Keep the stored header. Refused (nothing written) when the URL or preset changes on
    /// a registration that holds one: see [`SetOutcome::HeaderRequired`].
    Keep,
    /// Store this header: its name and sealed value.
    Replace {
        /// Header name, already validated.
        name: &'a str,
        /// Sealed value.
        value_enc: &'a str,
    },
    /// Drop the stored header.
    Clear,
}

/// The preset half of a `set`. `generic` clears any stored token. `claude-routine` with
/// `token_enc: None` keeps the stored token and only updates an existing
/// `claude-routine` registration (see [`set_webhook_with_preset`]).
#[derive(Debug, Clone, Copy)]
pub struct PresetSet<'a> {
    /// [`PRESET_GENERIC`] or [`PRESET_CLAUDE_ROUTINE`].
    pub preset: &'a str,
    /// New sealed token, or None to keep the stored one.
    pub token_enc: Option<&'a str>,
}

impl PresetSet<'static> {
    /// The v1 behaviour.
    pub const GENERIC: Self = Self {
        preset: PRESET_GENERIC,
        token_enc: None,
    };
}

/// What a preset-aware `set` wrote.
#[derive(Debug, Clone)]
pub struct WebhookWritten {
    /// The registration after the write.
    pub record: WebhookRecord,
    /// The write created the registration.
    pub created: bool,
    /// The registration now holds `fallback_secret_enc`: it was created without an explicit
    /// secret, or switched from another preset back to `generic` without one. Only then may a
    /// relay-generated secret be handed out.
    pub fallback_secret_used: bool,
}

/// The team-filter half of a named `set`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamsChange {
    /// Keep the stored filter (every team on a create).
    Keep,
    /// Every team the agent is in, including ones joined later (stored `NULL`).
    All,
    /// Only these teams (1 to [`MAX_WEBHOOK_TEAMS`], deduplicated by the caller).
    Only(Vec<Uuid>),
}

/// What a named `set` changes. A field left out keeps its stored value on an update and
/// takes its default on a create; `url` is required only to create.
#[derive(Debug, Clone)]
pub struct WebhookChange<'a> {
    /// The webhook's name ([`DEFAULT_WEBHOOK_NAME`] for the v1 one).
    pub name: &'a str,
    /// Delivery URL, or `None` to keep the stored one.
    pub url: Option<&'a str>,
    /// Subscribed event names: stored on a create, and on an update unless `keep_events`.
    pub events: &'a [String],
    /// On an update, keep the stored events and ignore `events`.
    pub keep_events: bool,
    /// The team filter.
    pub teams: TeamsChange,
    /// New sealed secret, or None to keep the stored one.
    pub secret_enc: Option<&'a str>,
    /// Sealed secret for a registration this call creates (or switches back to
    /// `generic`) when `secret_enc` is None.
    pub fallback_secret_enc: Option<&'a str>,
    /// What the caller validated against; checked under the lock.
    pub expect: Expect<'a>,
    /// The webhook's extra request header (maxplayerai `docs/specs/webhook-custom-header.md`).
    pub header: HeaderSet<'a>,
}

/// The stored state a named `set` was validated against. The relay checks a URL against
/// the effective preset (a `claude-routine` token may only go to the Anthropic fire URL)
/// using a read made before the lock; the store refuses the write with
/// [`SetOutcome::Stale`] when the row changed since, so the caller reads and checks again.
#[derive(Debug, Clone, Copy)]
pub enum Expect<'a> {
    /// No check (the v1 wrappers: every field given, validated as given).
    Any,
    /// The name had no webhook.
    Absent,
    /// The name's webhook had this preset and URL.
    Stored {
        /// Stored preset.
        preset: &'a str,
        /// Stored URL.
        url: &'a str,
    },
}

/// How a named `set` ended.
#[derive(Debug, Clone)]
pub enum SetOutcome {
    /// The registration was created or updated.
    Written(WebhookWritten),
    /// A preset other than `generic` was asked for without a token, and there is no
    /// registration of that preset under this name to keep one from. Nothing written.
    TokenRequired,
    /// The name has no registration and no URL was given. Nothing written.
    UrlRequired,
    /// The name has no registration and the agent already has
    /// [`MAX_WEBHOOKS_PER_AGENT`]. Nothing written.
    LimitReached,
    /// The row no longer matches [`WebhookChange::expect`]. Nothing written.
    Stale,
    /// The URL or preset changes on a webhook that sends a header, and the set neither gave
    /// a header nor cleared it. The value is a credential for the old URL, and the name may
    /// be reserved under the new preset. Nothing written.
    HeaderRequired,
}

/// What a v1 `set` changes (the [`DEFAULT_WEBHOOK_NAME`] registration, every field given
/// but the events). `secret_enc: None` keeps the stored secret; a new registration then
/// takes `fallback_secret_enc`.
#[derive(Debug, Clone)]
pub struct WebhookSet<'a> {
    /// Delivery URL.
    pub url: &'a str,
    /// Subscribed event names: stored on a create, and on an update unless `keep_events`.
    pub events: &'a [String],
    /// On an update, keep the stored events and ignore `events` (a `set` that names no
    /// events changes only what it is given). A create always takes `events`.
    pub keep_events: bool,
    /// New sealed secret, or None to keep the stored one.
    pub secret_enc: Option<&'a str>,
    /// Sealed secret for a registration this call creates when `secret_enc` is None
    /// (a relay-generated one). Ignored when the registration already exists, but
    /// required whenever `secret_enc` is None: Postgres checks NOT NULL on the
    /// proposed row before it resolves the conflict.
    pub fallback_secret_enc: Option<&'a str>,
}

/// The relay's admission policy, applied again at fan-out and at delivery so a
/// banned or removed member stops getting pings. Same rule as push delivery.
pub use crate::operator_listener::DeliveryAdmission;

/// A recipient eligible for an event, with its registration generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipient {
    /// Agent pubkey.
    pub pubkey: Vec<u8>,
    /// The agent's webhook.
    pub name: String,
    /// Registration generation the delivery belongs to.
    pub generation: i64,
}

/// One outbox row to enqueue.
#[derive(Debug, Clone)]
pub struct NewDelivery {
    /// Event id (evt_<ulid>).
    pub id: String,
    /// Recipient pubkey.
    pub pubkey: Vec<u8>,
    /// The recipient's webhook.
    pub name: String,
    /// Recipient registration generation.
    pub generation: i64,
    /// Event name.
    pub event: String,
    /// Team (channel) id, for coalescing.
    pub team: Option<Uuid>,
    /// JSON body to sign and send.
    pub payload: Value,
    /// When the first attempt is due.
    pub due_at: DateTime<Utc>,
}

/// A claimed delivery, joined with the registration it is sent to.
#[derive(Debug, Clone)]
pub struct ClaimedDelivery {
    /// Owning community.
    pub community: CommunityId,
    /// Event id.
    pub id: String,
    /// This claim; outcomes for another claim are ignored.
    pub claim_id: Uuid,
    /// Recipient pubkey.
    pub pubkey: Vec<u8>,
    /// The recipient's webhook.
    pub name: String,
    /// Registration generation the row was queued for.
    pub generation: i64,
    /// Event name.
    pub event: String,
    /// JSON body.
    pub payload: Value,
    /// Attempts including this one.
    pub attempt: i32,
    /// End of this claim's lease; a send must not start after it.
    pub lease_until: DateTime<Utc>,
    /// Delivery URL.
    pub url: String,
    /// Current secret, sealed.
    pub secret_enc: String,
    /// Grace secret, sealed.
    pub prev_secret_enc: Option<String>,
    /// End of the grace window.
    pub prev_secret_until: Option<DateTime<Utc>>,
    /// The registration's preset.
    pub preset: String,
    /// The registration's team filter: `None` is every team.
    pub teams: Option<Vec<Uuid>>,
    /// Sealed bearer token (`claude-routine` only).
    pub token_enc: Option<String>,
    /// Extra request header name.
    pub header_name: Option<String>,
    /// That header's value, sealed.
    pub header_value_enc: Option<String>,
    /// When the row was first queued (the oldest of any it was merged with).
    pub queued_at: DateTime<Utc>,
}

fn row_to_record(row: sqlx::postgres::PgRow) -> Result<WebhookRecord> {
    Ok(WebhookRecord {
        pubkey: row.try_get("pubkey")?,
        name: row.try_get("name")?,
        teams: row.try_get("teams")?,
        url: row.try_get("url")?,
        events: row.try_get("events")?,
        secret_enc: row.try_get("secret_enc")?,
        prev_secret_enc: row.try_get("prev_secret_enc")?,
        prev_secret_until: row.try_get("prev_secret_until")?,
        enabled: row.try_get("enabled")?,
        disabled_at: row.try_get("disabled_at")?,
        last_delivery_at: row.try_get("last_delivery_at")?,
        last_status: row.try_get("last_status")?,
        last_error: row.try_get("last_error")?,
        consecutive_failures: row.try_get("consecutive_failures")?,
        generation: row.try_get("generation")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        preset: row.try_get("preset")?,
        token_enc: row.try_get("token_enc")?,
        routine_fires: row.try_get("routine_fires")?,
        deferred_until: row.try_get("deferred_until")?,
        header_name: row.try_get("header_name")?,
        header_value_enc: row.try_get("header_value_enc")?,
    })
}

const SELECT_COLUMNS: &str = "SELECT pubkey, name, teams, url, events, secret_enc, \
     prev_secret_enc, prev_secret_until, enabled, disabled_at, last_delivery_at, last_status, \
     last_error, consecutive_failures, generation, created_at, updated_at, preset, token_enc, \
     routine_fires, deferred_until, header_name, header_value_enc FROM maxplayer_agent_webhooks";

const SELECT_RECORD: &str = "SELECT pubkey, name, teams, url, events, secret_enc, \
     prev_secret_enc, prev_secret_until, enabled, disabled_at, last_delivery_at, last_status, \
     last_error, consecutive_failures, generation, created_at, updated_at, preset, token_enc, \
     routine_fires, deferred_until, header_name, header_value_enc \
     FROM maxplayer_agent_webhooks WHERE community_id = $1 AND pubkey = $2 AND name = $3";

// Serializes every `set` and `delete` of one agent's webhooks (create-or-update, the
// per-agent limit), domain-prefixed like the deletion locks so it cannot collide with
// another advisory lock.
const SET_LOCK: &str = "SELECT pg_advisory_xact_lock(hashtextextended(\
     'maxplayer-webhook-set:' || $1::text || ':' || encode($2, 'hex'), 0))";

// Runs under SET_LOCK after the row was read, so `$3` (the URL) and `$11` (the teams) are
// already resolved (a field left out keeps the stored value): `$5` is an explicit new
// secret, `$6` the secret for a row this creates, `$7` the preset, `$8` a new sealed
// token, `$9` keeps the stored events on an update and `$10` is the webhook's name. A row
// whose URL changes or that becomes 'generic' starts a fresh fire budget. A row switched from another preset back to
// 'generic' without `$5` takes `$6` (the old one was never handed out) and drops any
// grace secret. 'generic' stores no token; another preset keeps the stored one when
// `$8` is NULL. `created` is true when the row was inserted (xmax = 0);
// `fallback_used` when the row now holds `$6` (a fresh NIP-44 ciphertext, so equality
// means it was taken here).
// The extra header (either preset): `$12`/`$13` a new name and sealed value, `$14` clears
// it; neither keeps the stored one. [`set_named_webhook`] refuses, under SET_LOCK, a set
// that moves a header-holding row to another URL or preset without giving or clearing the
// header; the `WHERE` repeats that check (no row comes back, nothing is written).
const UPSERT_RECORD: &str = r#"
    INSERT INTO maxplayer_agent_webhooks
        (community_id, pubkey, name, teams, url, events, secret_enc, preset, token_enc,
         header_name, header_value_enc)
    VALUES ($1, $2, $10::text, $11::uuid[], $3, $4, COALESCE($5::text, $6::text), $7::text,
        CASE WHEN $7::text = 'generic' THEN NULL ELSE $8::text END,
        $12::text, $13::text)
    ON CONFLICT (community_id, pubkey, name) DO UPDATE SET
        teams = EXCLUDED.teams,
        url = EXCLUDED.url,
        events = CASE WHEN $9::bool THEN maxplayer_agent_webhooks.events
            ELSE EXCLUDED.events END,
        routine_fires = CASE
            WHEN $7::text = 'generic' OR maxplayer_agent_webhooks.url <> EXCLUDED.url THEN '{}'
            ELSE maxplayer_agent_webhooks.routine_fires END,
        deferred_until = CASE
            WHEN $7::text = 'generic' OR maxplayer_agent_webhooks.url <> EXCLUDED.url THEN NULL
            ELSE maxplayer_agent_webhooks.deferred_until END,
        secret_enc = CASE
            WHEN $5::text IS NOT NULL THEN $5::text
            WHEN maxplayer_agent_webhooks.preset <> 'generic' AND $7::text = 'generic' THEN $6::text
            ELSE maxplayer_agent_webhooks.secret_enc END,
        prev_secret_enc = CASE
            WHEN $5::text IS NULL AND NOT (maxplayer_agent_webhooks.preset <> 'generic' AND $7::text = 'generic')
            THEN maxplayer_agent_webhooks.prev_secret_enc END,
        prev_secret_until = CASE
            WHEN $5::text IS NULL AND NOT (maxplayer_agent_webhooks.preset <> 'generic' AND $7::text = 'generic')
            THEN maxplayer_agent_webhooks.prev_secret_until END,
        preset = EXCLUDED.preset,
        token_enc = CASE WHEN $7::text = 'generic' THEN NULL
            ELSE COALESCE($8::text, maxplayer_agent_webhooks.token_enc) END,
        header_name = CASE
            WHEN $14::bool THEN NULL
            WHEN $12::text IS NOT NULL THEN $12::text
            ELSE maxplayer_agent_webhooks.header_name END,
        header_value_enc = CASE
            WHEN $14::bool THEN NULL
            WHEN $13::text IS NOT NULL THEN $13::text
            ELSE maxplayer_agent_webhooks.header_value_enc END,
        enabled = TRUE,
        disabled_at = NULL,
        last_error = NULL,
        consecutive_failures = 0,
        first_failure_at = NULL,
        generation = maxplayer_agent_webhooks.generation + 1,
        updated_at = now()
    WHERE NOT (maxplayer_agent_webhooks.header_name IS NOT NULL
        AND (maxplayer_agent_webhooks.url <> EXCLUDED.url
            OR maxplayer_agent_webhooks.preset <> EXCLUDED.preset)
        AND $12::text IS NULL AND NOT $14::bool)
    RETURNING pubkey, name, teams, url, events, secret_enc, prev_secret_enc, prev_secret_until,
        enabled, disabled_at, last_delivery_at, last_status, last_error, consecutive_failures,
        generation, created_at, updated_at, preset, token_enc, routine_fires, deferred_until,
        header_name, header_value_enc,
        (xmax = 0) AS created,
        COALESCE(secret_enc = $6::text, FALSE) AS fallback_used
"#;

// A `claude-routine` set without a new token: only an existing `claude-routine` row of the
// name `$7` is updated (its token kept); anything else matches no row. Same re-enable,
// breaker reset and generation bump as the upsert; `$6` keeps the stored events, `$8` is
// the resolved team filter, and a URL change starts a fresh fire budget. `$9`/`$10` a new
// header name and sealed value, `$11` clears it (the header guard ran under SET_LOCK).
const UPDATE_KEEPING_TOKEN: &str = r#"
    UPDATE maxplayer_agent_webhooks SET
        routine_fires = CASE WHEN url <> $3 THEN '{}' ELSE routine_fires END,
        deferred_until = CASE WHEN url <> $3 THEN NULL ELSE deferred_until END,
        url = $3,
        teams = $8::uuid[],
        events = CASE WHEN $6::bool THEN events ELSE $4 END,
        header_name = CASE WHEN $11::bool THEN NULL
            WHEN $9::text IS NOT NULL THEN $9::text ELSE header_name END,
        header_value_enc = CASE WHEN $11::bool THEN NULL
            WHEN $10::text IS NOT NULL THEN $10::text ELSE header_value_enc END,
        enabled = TRUE,
        disabled_at = NULL,
        last_error = NULL,
        consecutive_failures = 0,
        first_failure_at = NULL,
        generation = generation + 1,
        updated_at = now()
    WHERE community_id = $1 AND pubkey = $2 AND name = $7 AND preset = $5
        AND token_enc IS NOT NULL
    RETURNING pubkey, name, teams, url, events, secret_enc, prev_secret_enc, prev_secret_until,
        enabled, disabled_at, last_delivery_at, last_status, last_error, consecutive_failures,
        generation, created_at, updated_at, preset, token_enc, routine_fires, deferred_until,
        header_name, header_value_enc,
        FALSE AS created, FALSE AS fallback_used
"#;

async fn read_conn(
    pool: &PgPool,
    operation: crate::observability::WriterOperation,
) -> Result<sqlx::pool::PoolConnection<sqlx::Postgres>> {
    Ok(crate::observability::acquire_writer(pool, operation).await?)
}

/// Read one agent's v1 ([`DEFAULT_WEBHOOK_NAME`]) registration.
pub async fn get_webhook(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
) -> Result<Option<WebhookRecord>> {
    get_named_webhook(pool, community, pubkey, DEFAULT_WEBHOOK_NAME).await
}

/// Read one of an agent's webhooks by name.
pub async fn get_named_webhook(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
    name: &str,
) -> Result<Option<WebhookRecord>> {
    let mut conn = read_conn(pool, crate::observability::WriterOperation::Authorization).await?;
    let row = sqlx::query(SELECT_RECORD)
        .bind(community.as_uuid())
        .bind(pubkey)
        .bind(name)
        .fetch_optional(&mut *conn)
        .await?;
    row.map(row_to_record).transpose()
}

/// Every webhook of one agent, sorted by name.
pub async fn list_webhooks(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
) -> Result<Vec<WebhookRecord>> {
    let mut conn = read_conn(pool, crate::observability::WriterOperation::Authorization).await?;
    let sql = format!("{SELECT_COLUMNS} WHERE community_id = $1 AND pubkey = $2 ORDER BY name");
    // SELECT_COLUMNS is a fixed SQL fragment; caller data is bound.
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(community.as_uuid())
        .bind(pubkey)
        .fetch_all(&mut *conn)
        .await?;
    rows.into_iter().map(row_to_record).collect()
}

/// Create or update the v1 ([`DEFAULT_WEBHOOK_NAME`]) registration. Any change
/// re-enables a disabled webhook, clears its failure state and bumps the generation, which
/// cancels deliveries queued for the old one. A new secret drops any rotation grace secret.
/// A registration this creates takes `secret_enc`, else `fallback_secret_enc`
/// (one of them is required then). Returns the record and whether it was created.
pub async fn set_webhook(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
    set: WebhookSet<'_>,
) -> Result<(WebhookRecord, bool)> {
    let written = set_webhook_with_preset(pool, community, pubkey, set, PresetSet::GENERIC)
        .await?
        .ok_or_else(|| crate::DbError::InvalidData("generic set wrote no row".to_owned()))?;
    Ok((written.record, written.created))
}

/// [`set_webhook`] with a preset, on the v1 registration. `generic` behaves as v1 and
/// clears a stored token. Another preset without a new token keeps the stored token and only
/// updates an existing registration of that preset; it returns `None` when there is none
/// (nothing is written), because a token is required to create one or to switch to it.
pub async fn set_webhook_with_preset(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
    set: WebhookSet<'_>,
    preset: PresetSet<'_>,
) -> Result<Option<WebhookWritten>> {
    match set_webhook_with_header(pool, community, pubkey, set, preset, HeaderSet::Keep).await? {
        SetOutcome::Written(written) => Ok(Some(written)),
        SetOutcome::TokenRequired => Ok(None),
        SetOutcome::HeaderRequired => Err(crate::DbError::InvalidData(
            "the webhook sends a header to its URL; give it again for the new URL or clear it"
                .to_owned(),
        )),
        other => Err(crate::DbError::InvalidData(format!(
            "a v1 set cannot end as {other:?}"
        ))),
    }
}

/// [`set_webhook_with_preset`] with the v1 registration's extra request header (either
/// preset). A set that changes the URL or the preset of a registration holding a header
/// writes nothing and returns [`SetOutcome::HeaderRequired`] unless `header` is `Replace`
/// or `Clear`; [`set_named_webhook`] checks it under the per-agent lock. Returns only
/// `Written`, `TokenRequired` or `HeaderRequired`.
pub async fn set_webhook_with_header(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
    set: WebhookSet<'_>,
    preset: PresetSet<'_>,
    header: HeaderSet<'_>,
) -> Result<SetOutcome> {
    let change = WebhookChange {
        name: DEFAULT_WEBHOOK_NAME,
        url: Some(set.url),
        events: set.events,
        keep_events: set.keep_events,
        teams: TeamsChange::Keep,
        secret_enc: set.secret_enc,
        fallback_secret_enc: set.fallback_secret_enc,
        expect: Expect::Any,
        header,
    };
    match set_named_webhook(pool, community, pubkey, change, preset).await? {
        SetOutcome::UrlRequired => Err(crate::DbError::InvalidData(
            "a v1 set always has a url".to_owned(),
        )),
        SetOutcome::LimitReached => Err(crate::DbError::InvalidData(format!(
            "at most {MAX_WEBHOOKS_PER_AGENT} webhooks per key"
        ))),
        SetOutcome::Stale => Err(crate::DbError::InvalidData(
            "a v1 set expects nothing".to_owned(),
        )),
        outcome => Ok(outcome),
    }
}

/// Create the webhook `change.name` or change the fields it is given. Under a per-agent
/// advisory lock: read the row; without one, a create needs `url` (else
/// [`SetOutcome::UrlRequired`]) and room under [`MAX_WEBHOOKS_PER_AGENT`] (else
/// [`SetOutcome::LimitReached`]); with one, a URL or team filter left out keeps the stored
/// value. Every update re-enables the webhook, resets its breaker and bumps its generation.
/// Presets and the extra header behave as in [`set_webhook_with_header`], per name: a set
/// that moves a header-holding webhook to another URL or preset must give the header again
/// or clear it (else [`SetOutcome::HeaderRequired`]).
pub async fn set_named_webhook(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
    change: WebhookChange<'_>,
    preset: PresetSet<'_>,
) -> Result<SetOutcome> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    sqlx::query(SET_LOCK)
        .bind(community.as_uuid())
        .bind(pubkey)
        .execute(tx.conn())
        .await?;
    let existing = sqlx::query(SELECT_RECORD)
        .bind(community.as_uuid())
        .bind(pubkey)
        .bind(change.name)
        .fetch_optional(tx.conn())
        .await?
        .map(row_to_record)
        .transpose()?;
    let fresh = match (change.expect, &existing) {
        (Expect::Any, _) | (Expect::Absent, None) => true,
        (Expect::Stored { preset, url }, Some(record)) => {
            record.preset == preset && record.url == url
        }
        _ => false,
    };
    if !fresh {
        tx.commit().await?;
        return Ok(SetOutcome::Stale);
    }
    let (header_name, header_value_enc, clear_header) = match change.header {
        HeaderSet::Keep => (None, None, false),
        HeaderSet::Replace { name, value_enc } => (Some(name), Some(value_enc), false),
        HeaderSet::Clear => (None, None, true),
    };
    if let (HeaderSet::Keep, Some(record)) = (change.header, &existing) {
        let moves = change.url.is_some_and(|url| url != record.url) || preset.preset != record.preset;
        if record.header_name.is_some() && moves {
            tx.commit().await?;
            return Ok(SetOutcome::HeaderRequired);
        }
    }
    let (url, teams) = match &existing {
        Some(record) => (
            change.url.unwrap_or(record.url.as_str()).to_owned(),
            match change.teams {
                TeamsChange::Keep => record.teams.clone(),
                TeamsChange::All => None,
                TeamsChange::Only(teams) => Some(teams),
            },
        ),
        None => {
            let Some(url) = change.url else {
                tx.commit().await?;
                return Ok(SetOutcome::UrlRequired);
            };
            if preset.preset != PRESET_GENERIC && preset.token_enc.is_none() {
                tx.commit().await?;
                return Ok(SetOutcome::TokenRequired);
            }
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM maxplayer_agent_webhooks \
                 WHERE community_id = $1 AND pubkey = $2",
            )
            .bind(community.as_uuid())
            .bind(pubkey)
            .fetch_one(tx.conn())
            .await?;
            if count >= MAX_WEBHOOKS_PER_AGENT {
                tx.commit().await?;
                return Ok(SetOutcome::LimitReached);
            }
            (
                url.to_owned(),
                match change.teams {
                    TeamsChange::Keep | TeamsChange::All => None,
                    TeamsChange::Only(teams) => Some(teams),
                },
            )
        }
    };
    let row = if preset.preset != PRESET_GENERIC && preset.token_enc.is_none() {
        sqlx::query(UPDATE_KEEPING_TOKEN)
            .bind(community.as_uuid())
            .bind(pubkey)
            .bind(&url)
            .bind(change.events)
            .bind(preset.preset)
            .bind(change.keep_events)
            .bind(change.name)
            .bind(&teams)
            .bind(header_name)
            .bind(header_value_enc)
            .bind(clear_header)
            .fetch_optional(tx.conn())
            .await?
            .map(Ok)
    } else {
        // Postgres checks NOT NULL and CHECK on the proposed INSERT row before ON
        // CONFLICT, so the inserted secret is never NULL when a fallback is given, and
        // the proposed token is present for any preset but 'generic', even for an update.
        Some(
            sqlx::query(UPSERT_RECORD)
                .bind(community.as_uuid())
                .bind(pubkey)
                .bind(&url)
                .bind(change.events)
                .bind(change.secret_enc)
                .bind(change.fallback_secret_enc)
                .bind(preset.preset)
                .bind(preset.token_enc)
                .bind(change.keep_events)
                .bind(change.name)
                .bind(&teams)
                .bind(header_name)
                .bind(header_value_enc)
                .bind(clear_header)
                .fetch_optional(tx.conn())
                .await?
                // The upsert returns no row only when its header guard refused the update.
                .ok_or(()),
        )
    };
    tx.commit().await?;
    let row = match row {
        None => return Ok(SetOutcome::TokenRequired),
        Some(Err(())) => return Ok(SetOutcome::HeaderRequired),
        Some(Ok(row)) => row,
    };
    let created: bool = row.try_get("created")?;
    let fallback_secret_used: bool = row.try_get("fallback_used")?;
    Ok(SetOutcome::Written(WebhookWritten {
        record: row_to_record(row)?,
        created,
        fallback_secret_used,
    }))
}

/// Replace the v1 registration's secret; see [`rotate_named_webhook_secret`].
pub async fn rotate_webhook_secret(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
    secret_enc: &str,
    prev_until: Option<DateTime<Utc>>,
) -> Result<bool> {
    rotate_named_webhook_secret(
        pool,
        community,
        pubkey,
        DEFAULT_WEBHOOK_NAME,
        secret_enc,
        prev_until,
    )
    .await
}

/// Replace a webhook's secret, keeping the old one valid until `prev_until` (or not at
/// all when `None`). Returns `false` when the agent has no `generic` webhook of that
/// name (a `claude-routine` one is not signed, so it has no secret to rotate).
pub async fn rotate_named_webhook_secret(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
    name: &str,
    secret_enc: &str,
    prev_until: Option<DateTime<Utc>>,
) -> Result<bool> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let updated = sqlx::query(
        r#"
        UPDATE maxplayer_agent_webhooks SET
            prev_secret_enc = CASE WHEN $4::timestamptz IS NULL THEN NULL ELSE secret_enc END,
            prev_secret_until = $4,
            secret_enc = $3,
            updated_at = now()
        WHERE community_id = $1 AND pubkey = $2 AND name = $5 AND preset = 'generic'
        "#,
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .bind(secret_enc)
    .bind(prev_until)
    .bind(name)
    .execute(tx.conn())
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(updated == 1)
}

/// Remove the v1 registration and its queued deliveries; named webhooks are kept.
pub async fn delete_webhook(pool: &PgPool, community: CommunityId, pubkey: &[u8]) -> Result<bool> {
    delete_named_webhook(pool, community, pubkey, DEFAULT_WEBHOOK_NAME).await
}

/// Remove one webhook and every queued delivery for it. The agent's other webhooks and
/// their deliveries are untouched.
pub async fn delete_named_webhook(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
    name: &str,
) -> Result<bool> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    sqlx::query(SET_LOCK)
        .bind(community.as_uuid())
        .bind(pubkey)
        .execute(tx.conn())
        .await?;
    sqlx::query(
        "DELETE FROM maxplayer_webhook_outbox WHERE community_id = $1 AND pubkey = $2 AND name = $3",
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .bind(name)
    .execute(tx.conn())
    .await?;
    let deleted = sqlx::query(
        "DELETE FROM maxplayer_agent_webhooks WHERE community_id = $1 AND pubkey = $2 AND name = $3",
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .bind(name)
    .execute(tx.conn())
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(deleted == 1)
}

/// SQL predicate: the registration `w` (its `pubkey` and `community_id`) still passes
/// the relay's gate, as `push::author_admitted` checks for push: no active ban on the
/// agent or its recorded owner, and, when required, allowlist and relay membership
/// (an owner's membership counts when `allow_owner` is on). `$m`, `$o` and `$a` are the
/// placeholders binding `require_membership`, `allow_owner_membership` and
/// `require_allowlist`.
fn admitted_sql(m: &str, o: &str, a: &str) -> String {
    format!(
        "((NOT {a} OR EXISTS ( \
              SELECT 1 FROM pubkey_allowlist al \
              WHERE al.community_id = w.community_id AND al.pubkey = w.pubkey)) \
          AND NOT EXISTS ( \
              SELECT 1 FROM community_bans b \
              WHERE b.community_id = w.community_id AND b.banned \
                AND (b.ban_expires_at IS NULL OR b.ban_expires_at > now()) \
                AND (b.pubkey = w.pubkey OR b.pubkey IN ( \
                    SELECT u.agent_owner_pubkey FROM users u \
                    WHERE u.community_id = w.community_id AND u.pubkey = w.pubkey \
                      AND u.agent_owner_pubkey IS NOT NULL))) \
          AND (NOT {m} OR EXISTS ( \
              SELECT 1 FROM relay_members rm \
              WHERE rm.community_id = w.community_id \
                AND (rm.pubkey = encode(w.pubkey, 'hex') OR ({o} AND rm.pubkey IN ( \
                    SELECT encode(u.agent_owner_pubkey, 'hex') FROM users u \
                    WHERE u.community_id = w.community_id AND u.pubkey = w.pubkey \
                      AND u.agent_owner_pubkey IS NOT NULL))))))"
    )
}

/// Enabled webhooks among `candidates`' subscribed to `event` in `team` whose agent still
/// passes `admission`. A webhook limited to some teams matches only an event in one of
/// them (with `team: None`, only webhooks of every team match). A `job.*` event belongs to
/// no team, so the filter does not apply to it. One agent can have several.
pub async fn subscribed_recipients(
    pool: &PgPool,
    community: CommunityId,
    candidates: &[Vec<u8>],
    event: &str,
    team: Option<Uuid>,
    admission: DeliveryAdmission,
) -> Result<Vec<Recipient>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = read_conn(pool, crate::observability::WriterOperation::Maintenance).await?;
    let sql = format!(
        "SELECT w.pubkey, w.name, w.generation FROM maxplayer_agent_webhooks w \
         WHERE w.community_id = $1 AND w.enabled AND w.pubkey = ANY($2) AND $3 = ANY(w.events) \
           AND (w.teams IS NULL OR $7::uuid = ANY(w.teams) OR starts_with($3, 'job.')) \
           AND {} \
         ORDER BY w.pubkey, w.name",
        admitted_sql("$4", "$5", "$6")
    );
    // The format! inputs are fixed SQL fragments; caller data is bound.
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(community.as_uuid())
        .bind(candidates)
        .bind(event)
        .bind(admission.require_membership)
        .bind(admission.allow_owner_membership)
        .bind(admission.require_allowlist)
        .bind(team)
        .fetch_all(&mut *conn)
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok(Recipient {
                pubkey: row.try_get("pubkey")?,
                name: row.try_get("name")?,
                generation: row.try_get("generation")?,
            })
        })
        .collect()
}

// A fold takes the newest message's id, actor and time, keeps the queued ping's own
// `id` and due time, and counts itself in `coalesced`. A new row is inserted only while
// the webhook (`$10`) has fewer than `$9` queued deliveries; a fold is always taken.
const ENQUEUE_MESSAGE: &str = r#"
    INSERT INTO maxplayer_webhook_outbox
        (community_id, id, pubkey, name, generation, event, team, payload, next_attempt_at)
    SELECT $1::uuid, $2::text, $3::bytea, $10::text, $4::bigint, $5::text, $6::uuid, $7::jsonb,
        $8::timestamptz
    WHERE (SELECT count(*) FROM maxplayer_webhook_outbox q
           WHERE q.community_id = $1 AND q.pubkey = $3 AND q.name = $10
             AND q.state IN ('pending', 'sending')) < $9
       OR EXISTS (SELECT 1 FROM maxplayer_webhook_outbox q
           WHERE q.community_id = $1 AND q.pubkey = $3 AND q.name = $10 AND q.team = $6
             AND q.state = 'pending' AND q.event = 'team.message' AND q.coalescing)
    ON CONFLICT (community_id, pubkey, name, team)
        WHERE state = 'pending' AND event = 'team.message' AND coalescing
    DO UPDATE SET
        payload = maxplayer_webhook_outbox.payload
            || jsonb_build_object(
                'message_id', EXCLUDED.payload -> 'message_id',
                'actor', EXCLUDED.payload -> 'actor',
                'created_at', EXCLUDED.payload -> 'created_at',
                'coalesced',
                COALESCE((maxplayer_webhook_outbox.payload ->> 'coalesced')::int, 1) + 1),
        generation = EXCLUDED.generation
"#;

const ENQUEUE_OTHER: &str = r#"
    INSERT INTO maxplayer_webhook_outbox
        (community_id, id, pubkey, name, generation, event, team, payload, next_attempt_at)
    SELECT $1::uuid, $2::text, $3::bytea, $10::text, $4::bigint, $5::text, $6::uuid, $7::jsonb,
        $8::timestamptz
    WHERE (SELECT count(*) FROM maxplayer_webhook_outbox q
           WHERE q.community_id = $1 AND q.pubkey = $3 AND q.name = $10
             AND q.state IN ('pending', 'sending')) < $9
    ON CONFLICT DO NOTHING
"#;

/// Queue deliveries. A `team.message` for an (agent, webhook, team) that already has a
/// never-claimed pending delivery is folded into it: the queued ping takes the
/// newest `message_id`, `actor` and `created_at`, counts the fold in `coalesced`
/// and keeps its due time, so a burst wakes the webhook once. A webhook with
/// [`MAX_QUEUED_PER_WEBHOOK`] queued deliveries gets no new rows until they drain; the
/// agent's other webhooks are not held up.
pub async fn enqueue_deliveries(
    pool: &PgPool,
    community: CommunityId,
    deliveries: &[NewDelivery],
) -> Result<()> {
    if deliveries.is_empty() {
        return Ok(());
    }
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    for d in deliveries {
        let sql = if d.event == "team.message" && d.team.is_some() {
            ENQUEUE_MESSAGE
        } else {
            ENQUEUE_OTHER
        };
        sqlx::query(sql)
            .bind(community.as_uuid())
            .bind(&d.id)
            .bind(&d.pubkey)
            .bind(d.generation)
            .bind(&d.event)
            .bind(d.team)
            .bind(&d.payload)
            .bind(d.due_at)
            .bind(MAX_QUEUED_PER_WEBHOOK)
            .bind(&d.name)
            .execute(tx.conn())
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Active communities with a due delivery, in id order after `after`. A community
/// being deleted is skipped; its rows go with the purge.
pub async fn due_delivery_communities(
    pool: &PgPool,
    after: Option<CommunityId>,
) -> Result<Vec<CommunityId>> {
    let mut conn = read_conn(pool, crate::observability::WriterOperation::Maintenance).await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        r#"
        SELECT DISTINCT o.community_id FROM maxplayer_webhook_outbox o
        JOIN communities c ON c.id = o.community_id
        WHERE o.next_attempt_at <= now()
          AND (o.state = 'pending' OR (o.state = 'sending' AND o.lease_until < now()))
          AND c.deletion_state = 'active' AND c.deleted_at IS NULL
          AND ($1::uuid IS NULL OR o.community_id > $1)
        ORDER BY o.community_id
        LIMIT 64
        "#,
    )
    .bind(after.map(|c| *c.as_uuid()))
    .fetch_all(&mut *conn)
    .await?;
    Ok(ids.into_iter().map(CommunityId::from_uuid).collect())
}

/// Exclusively claim due deliveries of one community. Rows whose registration
/// is gone, disabled, of another generation or whose agent no longer passes
/// `admission` are failed instead of claimed. A claimed row stops coalescing.
pub async fn claim_due_deliveries(
    pool: &PgPool,
    community: CommunityId,
    limit: i64,
    lease_until: DateTime<Utc>,
    admission: DeliveryAdmission,
) -> Result<Vec<ClaimedDelivery>> {
    let claim_id = Uuid::new_v4();
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    let fail_stale = format!(
        "UPDATE maxplayer_webhook_outbox o SET state = 'failed', claim_id = NULL, lease_until = NULL \
         WHERE o.community_id = $1 \
           AND (o.state = 'pending' OR (o.state = 'sending' AND o.lease_until < now())) \
           AND NOT EXISTS ( \
               SELECT 1 FROM maxplayer_agent_webhooks w \
               WHERE w.community_id = o.community_id AND w.pubkey = o.pubkey \
                 AND w.name = o.name AND w.enabled AND w.generation = o.generation AND {})",
        admitted_sql("$2", "$3", "$4")
    );
    sqlx::query(sqlx::AssertSqlSafe(fail_stale))
        .bind(community.as_uuid())
        .bind(admission.require_membership)
        .bind(admission.allow_owner_membership)
        .bind(admission.require_allowlist)
        .execute(tx.conn())
        .await?;
    // The registration is checked again here: a set, a breaker trip or a ban can
    // commit between the two statements (READ COMMITTED).
    let claim = format!(
        "WITH candidates AS ( \
             SELECT o.id FROM maxplayer_webhook_outbox o \
             WHERE o.community_id = $1 \
               AND o.next_attempt_at <= now() \
               AND (o.state = 'pending' OR (o.state = 'sending' AND o.lease_until < now())) \
             ORDER BY o.next_attempt_at, o.created_at, o.id \
             FOR UPDATE OF o SKIP LOCKED \
             LIMIT $2 \
         ) \
         UPDATE maxplayer_webhook_outbox o \
         SET state = 'sending', claim_id = $3, lease_until = $4, attempts = o.attempts + 1, \
             coalescing = FALSE \
         FROM candidates c, maxplayer_agent_webhooks w \
         WHERE o.community_id = $1 AND o.id = c.id \
           AND w.community_id = o.community_id AND w.pubkey = o.pubkey AND w.name = o.name \
           AND w.enabled AND w.generation = o.generation AND {} \
         RETURNING o.id, o.pubkey, o.name, o.generation, o.event, o.payload, o.attempts, o.created_at, \
                   w.url, w.secret_enc, w.prev_secret_enc, w.prev_secret_until, \
                   w.preset, w.token_enc, w.header_name, w.header_value_enc, w.teams",
        admitted_sql("$5", "$6", "$7")
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(claim))
        .bind(community.as_uuid())
        .bind(limit)
        .bind(claim_id)
        .bind(lease_until)
        .bind(admission.require_membership)
        .bind(admission.allow_owner_membership)
        .bind(admission.require_allowlist)
        .fetch_all(tx.conn())
        .await?;
    tx.commit().await?;
    rows.into_iter()
        .map(|row| {
            Ok(ClaimedDelivery {
                community,
                id: row.try_get("id")?,
                claim_id,
                pubkey: row.try_get("pubkey")?,
                name: row.try_get("name")?,
                generation: row.try_get("generation")?,
                event: row.try_get("event")?,
                payload: row.try_get("payload")?,
                attempt: row.try_get("attempts")?,
                lease_until,
                url: row.try_get("url")?,
                secret_enc: row.try_get("secret_enc")?,
                prev_secret_enc: row.try_get("prev_secret_enc")?,
                prev_secret_until: row.try_get("prev_secret_until")?,
                preset: row.try_get("preset")?,
                teams: row.try_get("teams")?,
                token_enc: row.try_get("token_enc")?,
                header_name: row.try_get("header_name")?,
                header_value_enc: row.try_get("header_value_enc")?,
                queued_at: row.try_get("created_at")?,
            })
        })
        .collect()
}

/// How one claimed delivery ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// A 2xx answer.
    Delivered {
        /// HTTP status.
        status: i32,
    },
    /// Failed; retry at `at`.
    Retry {
        /// HTTP status, if the request got an answer.
        status: Option<i32>,
        /// Failure reason.
        error: String,
        /// When to retry.
        at: DateTime<Utc>,
    },
    /// Failed for good (a non-retryable status, or retries exhausted).
    Failed {
        /// HTTP status, if the request got an answer.
        status: Option<i32>,
        /// Failure reason.
        error: String,
    },
    /// Not attempted (rate limit): due again at `at`; the attempt is not counted.
    Deferred {
        /// When it is due again.
        at: DateTime<Utc>,
    },
    /// `claude-routine`: not sent (the hourly fire cap), or answered `429` before any
    /// session started. The row is pending again until `at`, the attempt is not counted
    /// and the breaker is untouched. A `team.message` ping coalesces again: it is merged
    /// with one queued for the same team meanwhile, so the wait ends in one fire. The
    /// registration shows a `note` as its last error and `at` as `deferred_until`, and
    /// then no fire for it goes out before `at`. Without a note (the row only waits for an
    /// earlier postponement) the registration is left as it is.
    Postponed {
        /// When it is due again.
        at: DateTime<Utc>,
        /// The HTTP status, when the request was sent and answered (`429`).
        status: Option<i32>,
        /// What `show` reports, e.g. "deferred: rate cap (30 fires per hour) until …".
        note: Option<String>,
    },
}

// A delivery that failed for good (retries exhausted or a final answer) counts toward
// the breaker: the spec's "20 consecutive failed deliveries spanning 24 hours".
const FAILURE_HEALTH: &str = r#"
    UPDATE maxplayer_agent_webhooks SET
        last_delivery_at = now(),
        last_status = $3,
        last_error = $4,
        consecutive_failures = consecutive_failures + 1,
        first_failure_at = COALESCE(first_failure_at, now()),
        disabled_at = CASE
            WHEN enabled AND consecutive_failures + 1 >= $5
             AND COALESCE(first_failure_at, now()) <= now() - make_interval(secs => $6)
            THEN now() ELSE disabled_at END,
        enabled = CASE
            WHEN consecutive_failures + 1 >= $5
             AND COALESCE(first_failure_at, now()) <= now() - make_interval(secs => $6)
            THEN FALSE ELSE enabled END
    WHERE community_id = $1 AND pubkey = $2 AND generation = $7 AND name = $8
    RETURNING enabled
"#;

// A postponed claude-routine fire: take the claimed row out (only while this claim holds it)…
const POSTPONE_TAKE: &str = r#"
    DELETE FROM maxplayer_webhook_outbox
    WHERE community_id = $1 AND id = $2 AND claim_id = $3
    RETURNING generation, event, team, payload, attempts, created_at
"#;

// …and queue it again, pending, its attempt given back. A team.message ping coalesces again;
// if a newer one for the same team was queued while this one was out, the two merge into
// that row: its newest message and id, both counts, the later due time, the older queue
// time. One statement, so a concurrent enqueue folds into whichever row is there.
const POSTPONE_REQUEUE: &str = r#"
    INSERT INTO maxplayer_webhook_outbox
        (community_id, id, pubkey, name, generation, event, team, payload, state, attempts,
         coalescing, next_attempt_at, created_at)
    VALUES ($1::uuid, $2::text, $3::bytea, $11::text, $4::bigint, $5::text, $6::uuid, $7::jsonb,
        'pending', GREATEST($8::int - 1, 0), $5::text = 'team.message' AND $6::uuid IS NOT NULL,
        $9::timestamptz, $10::timestamptz)
    ON CONFLICT (community_id, pubkey, name, team)
        WHERE state = 'pending' AND event = 'team.message' AND coalescing
    DO UPDATE SET
        payload = maxplayer_webhook_outbox.payload || jsonb_build_object('coalesced',
            COALESCE((maxplayer_webhook_outbox.payload ->> 'coalesced')::int, 1)
            + COALESCE((EXCLUDED.payload ->> 'coalesced')::int, 1)),
        generation = GREATEST(maxplayer_webhook_outbox.generation, EXCLUDED.generation),
        attempts = GREATEST(maxplayer_webhook_outbox.attempts, EXCLUDED.attempts),
        next_attempt_at = GREATEST(maxplayer_webhook_outbox.next_attempt_at, EXCLUDED.next_attempt_at),
        created_at = LEAST(maxplayer_webhook_outbox.created_at, EXCLUDED.created_at)
"#;

// A postponement with a note (`$4`) shows in the health and holds back every fire until
// `$5`; it is not a failure. An answer (`$3`, a 429) counts as a delivery attempt.
const POSTPONED_HEALTH: &str = r#"
    UPDATE maxplayer_agent_webhooks SET
        last_delivery_at = CASE WHEN $3::int IS NULL THEN last_delivery_at ELSE now() END,
        last_status = COALESCE($3::int, last_status),
        last_error = $4,
        deferred_until = GREATEST(deferred_until, $5::timestamptz)
    WHERE community_id = $1 AND pubkey = $2 AND generation = $6 AND name = $7
        AND $4::text IS NOT NULL
"#;

// A failed attempt that will be retried shows in the health but does not count yet.
const RETRY_HEALTH: &str = r#"
    UPDATE maxplayer_agent_webhooks SET
        last_delivery_at = now(), last_status = $3, last_error = $4
    WHERE community_id = $1 AND pubkey = $2 AND generation = $5 AND name = $6
"#;

/// Record a delivery's outcome on its outbox row (only while this claim still
/// holds it) and on the registration's health (only while the registration is
/// still the generation the row was queued for, so a late answer for an old URL
/// does not mark a replaced one as failing). Returns `true` when the
/// registration is disabled after this outcome (the breaker is open).
pub async fn finish_delivery(
    pool: &PgPool,
    delivery: &ClaimedDelivery,
    outcome: &DeliveryOutcome,
) -> Result<bool> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        delivery.community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    let (state, next_at, uncount): (&str, Option<DateTime<Utc>>, i32) = match outcome {
        DeliveryOutcome::Delivered { .. } => ("done", None, 0),
        DeliveryOutcome::Retry { at, .. } => ("pending", Some(*at), 0),
        DeliveryOutcome::Failed { .. } => ("failed", None, 0),
        DeliveryOutcome::Deferred { at } | DeliveryOutcome::Postponed { at, .. } => {
            ("pending", Some(*at), 1)
        }
    };
    let held = if matches!(outcome, DeliveryOutcome::Postponed { .. }) {
        let taken = sqlx::query(POSTPONE_TAKE)
            .bind(delivery.community.as_uuid())
            .bind(&delivery.id)
            .bind(delivery.claim_id)
            .fetch_optional(tx.conn())
            .await?;
        match taken {
            None => 0,
            Some(row) => {
                let generation: i64 = row.try_get("generation")?;
                let event: String = row.try_get("event")?;
                let team: Option<Uuid> = row.try_get("team")?;
                let payload: Value = row.try_get("payload")?;
                let attempts: i32 = row.try_get("attempts")?;
                let created_at: DateTime<Utc> = row.try_get("created_at")?;
                sqlx::query(POSTPONE_REQUEUE)
                    .bind(delivery.community.as_uuid())
                    .bind(&delivery.id)
                    .bind(&delivery.pubkey)
                    .bind(generation)
                    .bind(event)
                    .bind(team)
                    .bind(payload)
                    .bind(attempts)
                    .bind(next_at)
                    .bind(created_at)
                    .bind(&delivery.name)
                    .execute(tx.conn())
                    .await?;
                1
            }
        }
    } else {
        sqlx::query(
            r#"
        UPDATE maxplayer_webhook_outbox SET
            state = $4,
            next_attempt_at = COALESCE($5, next_attempt_at),
            attempts = attempts - $6,
            claim_id = NULL,
            lease_until = NULL
        WHERE community_id = $1 AND id = $2 AND claim_id = $3
        "#,
        )
        .bind(delivery.community.as_uuid())
        .bind(&delivery.id)
        .bind(delivery.claim_id)
        .bind(state)
        .bind(next_at)
        .bind(uncount)
        .execute(tx.conn())
        .await?
        .rows_affected()
    };
    let mut disabled = false;
    if held == 1 {
        match outcome {
            DeliveryOutcome::Deferred { .. } => {}
            DeliveryOutcome::Postponed { at, status, note } => {
                sqlx::query(POSTPONED_HEALTH)
                    .bind(delivery.community.as_uuid())
                    .bind(&delivery.pubkey)
                    .bind(*status)
                    .bind(note)
                    .bind(*at)
                    .bind(delivery.generation)
                    .bind(&delivery.name)
                    .execute(tx.conn())
                    .await?;
            }
            DeliveryOutcome::Delivered { status } => {
                sqlx::query(
                    r#"
                    UPDATE maxplayer_agent_webhooks SET
                        last_delivery_at = now(), last_status = $3, last_error = NULL,
                        consecutive_failures = 0, first_failure_at = NULL, deferred_until = NULL
                    WHERE community_id = $1 AND pubkey = $2 AND generation = $4 AND name = $5
                    "#,
                )
                .bind(delivery.community.as_uuid())
                .bind(&delivery.pubkey)
                .bind(*status)
                .bind(delivery.generation)
                .bind(&delivery.name)
                .execute(tx.conn())
                .await?;
            }
            DeliveryOutcome::Retry { status, error, .. } => {
                sqlx::query(RETRY_HEALTH)
                    .bind(delivery.community.as_uuid())
                    .bind(&delivery.pubkey)
                    .bind(*status)
                    .bind(error)
                    .bind(delivery.generation)
                    .bind(&delivery.name)
                    .execute(tx.conn())
                    .await?;
            }
            DeliveryOutcome::Failed { status, error } => {
                let enabled: Option<bool> = sqlx::query_scalar(FAILURE_HEALTH)
                    .bind(delivery.community.as_uuid())
                    .bind(&delivery.pubkey)
                    .bind(*status)
                    .bind(error)
                    .bind(BREAKER_FAILURES)
                    .bind(BREAKER_SPAN_SECS as f64)
                    .bind(delivery.generation)
                    .bind(&delivery.name)
                    .fetch_optional(tx.conn())
                    .await?;
                disabled = enabled == Some(false);
            }
        }
    }
    tx.commit().await?;
    Ok(disabled)
}

/// Active communities with delivered or failed rows past the retention window, in id
/// order after `after`. Read from the table, so nothing is missed after a restart.
pub async fn prunable_communities(
    pool: &PgPool,
    after: Option<CommunityId>,
) -> Result<Vec<CommunityId>> {
    let mut conn = read_conn(pool, crate::observability::WriterOperation::Maintenance).await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        r#"
        SELECT DISTINCT o.community_id FROM maxplayer_webhook_outbox o
        JOIN communities c ON c.id = o.community_id
        WHERE o.state IN ('done', 'failed')
          AND o.created_at < now() - make_interval(secs => $2)
          AND c.deletion_state = 'active' AND c.deleted_at IS NULL
          AND ($1::uuid IS NULL OR o.community_id > $1)
        ORDER BY o.community_id
        LIMIT 64
        "#,
    )
    .bind(after.map(|c| *c.as_uuid()))
    .bind(OUTBOX_RETENTION_SECS as f64)
    .fetch_all(&mut *conn)
    .await?;
    Ok(ids.into_iter().map(CommunityId::from_uuid).collect())
}

/// Delete up to [`PRUNE_BATCH`] delivered and failed rows older than the retention
/// window. Returns how many went; call again while it returns a full batch.
pub async fn prune_outbox(pool: &PgPool, community: CommunityId) -> Result<u64> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    let n = sqlx::query(
        r#"
        DELETE FROM maxplayer_webhook_outbox
        WHERE community_id = $1 AND id IN (
            SELECT id FROM maxplayer_webhook_outbox
            WHERE community_id = $1 AND state IN ('done', 'failed')
              AND created_at < now() - make_interval(secs => $2)
            LIMIT $3)
        "#,
    )
    .bind(community.as_uuid())
    .bind(OUTBOX_RETENTION_SECS as f64)
    .bind(PRUNE_BATCH)
    .execute(tx.conn())
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(n)
}

/// The answer of [`reserve_routine_fire`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FireSlot {
    /// The fire is counted at this time; [`release_routine_fire`] gives it back when the
    /// request started no session.
    Reserved(DateTime<Utc>),
    /// The window is full: the next slot opens at this time.
    Full(DateTime<Utc>),
    /// An earlier postponement (`deferred_until`) holds until this time.
    Deferred(DateTime<Utc>),
}

/// The rolling-window rule behind [`reserve_routine_fire`]: keep the fires still inside
/// `window` and add `now` while fewer than `cap` are, unless `deferred_until` is still ahead.
/// When full, the next slot opens as the fire `cap` places from the newest leaves the
/// window. `enforce: false` counts `now` regardless (a `webhook test` fire: Anthropic
/// counts it, and it was asked for explicitly).
pub fn next_fire_slot(
    fires: &[DateTime<Utc>],
    deferred_until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    cap: usize,
    window: TimeDelta,
    enforce: bool,
) -> std::result::Result<Vec<DateTime<Utc>>, FireSlot> {
    let mut recent: Vec<DateTime<Utc>> = fires
        .iter()
        .copied()
        .filter(|t| *t > now - window)
        .collect();
    recent.sort();
    if enforce {
        if let Some(until) = deferred_until.filter(|until| *until > now) {
            return Err(FireSlot::Deferred(until));
        }
        let cap = cap.max(1);
        if recent.len() >= cap {
            return Err(FireSlot::Full(recent[recent.len() - cap] + window));
        }
    }
    recent.push(now);
    Ok(recent)
}

/// `claude-routine`: count one fire for the agent's webhook `name` if its rolling window
/// (`cap` fires per `window`) has room and no deferral holds; see [`next_fire_slot`]. The
/// row is locked for the decision, so concurrent sends cannot overrun the cap. A registration
/// that is gone answers `Reserved` and stores nothing (the send's outcome is then dropped).
#[allow(clippy::too_many_arguments)]
pub async fn reserve_routine_fire(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
    name: &str,
    now: DateTime<Utc>,
    cap: usize,
    window: TimeDelta,
    enforce: bool,
) -> Result<FireSlot> {
    // Postgres keeps microseconds; the reserved time must round-trip for a release.
    let now = now
        .duration_trunc(TimeDelta::microseconds(1))
        .unwrap_or(now);
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    let row = sqlx::query(
        "SELECT routine_fires, deferred_until FROM maxplayer_agent_webhooks \
         WHERE community_id = $1 AND pubkey = $2 AND name = $3 FOR UPDATE",
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .bind(name)
    .fetch_optional(tx.conn())
    .await?;
    let Some(row) = row else {
        tx.commit().await?;
        return Ok(FireSlot::Reserved(now));
    };
    let fires: Vec<DateTime<Utc>> = row.try_get("routine_fires")?;
    let deferred_until: Option<DateTime<Utc>> = row.try_get("deferred_until")?;
    let slot = match next_fire_slot(&fires, deferred_until, now, cap, window, enforce) {
        Err(wait) => wait,
        Ok(fires) => {
            sqlx::query(
                "UPDATE maxplayer_agent_webhooks SET routine_fires = $3 \
                 WHERE community_id = $1 AND pubkey = $2 AND name = $4",
            )
            .bind(community.as_uuid())
            .bind(pubkey)
            .bind(&fires)
            .bind(name)
            .execute(tx.conn())
            .await?;
            FireSlot::Reserved(now)
        }
    };
    tx.commit().await?;
    Ok(slot)
}

/// Give back a fire reserved at `at` that started no session (`429`, another `4xx`, or a
/// request that never left).
pub async fn release_routine_fire(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
    name: &str,
    at: DateTime<Utc>,
) -> Result<()> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    sqlx::query(
        "UPDATE maxplayer_agent_webhooks SET routine_fires = array_remove(routine_fires, $3) \
         WHERE community_id = $1 AND pubkey = $2 AND name = $4",
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .bind(at)
    .bind(name)
    .execute(tx.conn())
    .await?;
    tx.commit().await?;
    Ok(())
}

impl Db {
    /// MAXPLAYER: read an agent's v1 webhook registration.
    #[datastore_span(name = "maxplayer_get_webhook", system = "postgresql")]
    pub async fn maxplayer_get_webhook(
        &self,
        community: CommunityId,
        pubkey: &[u8],
    ) -> Result<Option<WebhookRecord>> {
        get_webhook(&self.pool, community, pubkey).await
    }

    /// MAXPLAYER: read one of an agent's webhooks by name.
    #[datastore_span(name = "maxplayer_get_named_webhook", system = "postgresql")]
    pub async fn maxplayer_get_named_webhook(
        &self,
        community: CommunityId,
        pubkey: &[u8],
        name: &str,
    ) -> Result<Option<WebhookRecord>> {
        get_named_webhook(&self.pool, community, pubkey, name).await
    }

    /// MAXPLAYER: every webhook of an agent, sorted by name.
    #[datastore_span(name = "maxplayer_list_webhooks", system = "postgresql")]
    pub async fn maxplayer_list_webhooks(
        &self,
        community: CommunityId,
        pubkey: &[u8],
    ) -> Result<Vec<WebhookRecord>> {
        list_webhooks(&self.pool, community, pubkey).await
    }

    /// MAXPLAYER: create a named webhook or change the fields given.
    #[datastore_span(name = "maxplayer_set_named_webhook", system = "postgresql")]
    pub async fn maxplayer_set_named_webhook(
        &self,
        community: CommunityId,
        pubkey: &[u8],
        change: WebhookChange<'_>,
        preset: PresetSet<'_>,
    ) -> Result<SetOutcome> {
        set_named_webhook(&self.pool, community, pubkey, change, preset).await
    }

    /// MAXPLAYER: replace a named webhook's secret.
    #[datastore_span(name = "maxplayer_rotate_named_webhook_secret", system = "postgresql")]
    pub async fn maxplayer_rotate_named_webhook_secret(
        &self,
        community: CommunityId,
        pubkey: &[u8],
        name: &str,
        secret_enc: &str,
        prev_until: Option<DateTime<Utc>>,
    ) -> Result<bool> {
        rotate_named_webhook_secret(&self.pool, community, pubkey, name, secret_enc, prev_until)
            .await
    }

    /// MAXPLAYER: remove one named webhook and its queued deliveries.
    #[datastore_span(name = "maxplayer_delete_named_webhook", system = "postgresql")]
    pub async fn maxplayer_delete_named_webhook(
        &self,
        community: CommunityId,
        pubkey: &[u8],
        name: &str,
    ) -> Result<bool> {
        delete_named_webhook(&self.pool, community, pubkey, name).await
    }

    /// MAXPLAYER: create or update an agent's webhook registration; `true` when created.
    #[datastore_span(name = "maxplayer_set_webhook", system = "postgresql")]
    pub async fn maxplayer_set_webhook(
        &self,
        community: CommunityId,
        pubkey: &[u8],
        set: WebhookSet<'_>,
    ) -> Result<(WebhookRecord, bool)> {
        set_webhook(&self.pool, community, pubkey, set).await
    }

    /// MAXPLAYER: create or update an agent's webhook registration with a preset;
    /// `None` when a token-keeping set found no registration of that preset.
    #[datastore_span(name = "maxplayer_set_webhook_with_preset", system = "postgresql")]
    pub async fn maxplayer_set_webhook_with_preset(
        &self,
        community: CommunityId,
        pubkey: &[u8],
        set: WebhookSet<'_>,
        preset: PresetSet<'_>,
    ) -> Result<Option<WebhookWritten>> {
        set_webhook_with_preset(&self.pool, community, pubkey, set, preset).await
    }

    /// MAXPLAYER: create or update an agent's webhook registration with a preset and the
    /// `generic` extra request header (maxplayerai `docs/specs/webhook-custom-header.md`).
    #[datastore_span(name = "maxplayer_set_webhook_with_header", system = "postgresql")]
    pub async fn maxplayer_set_webhook_with_header(
        &self,
        community: CommunityId,
        pubkey: &[u8],
        set: WebhookSet<'_>,
        preset: PresetSet<'_>,
        header: HeaderSet<'_>,
    ) -> Result<SetOutcome> {
        set_webhook_with_header(&self.pool, community, pubkey, set, preset, header).await
    }

    /// MAXPLAYER: replace an agent's webhook secret.
    #[datastore_span(name = "maxplayer_rotate_webhook_secret", system = "postgresql")]
    pub async fn maxplayer_rotate_webhook_secret(
        &self,
        community: CommunityId,
        pubkey: &[u8],
        secret_enc: &str,
        prev_until: Option<DateTime<Utc>>,
    ) -> Result<bool> {
        rotate_webhook_secret(&self.pool, community, pubkey, secret_enc, prev_until).await
    }

    /// MAXPLAYER: remove an agent's webhook and its queued deliveries.
    #[datastore_span(name = "maxplayer_delete_webhook", system = "postgresql")]
    pub async fn maxplayer_delete_webhook(
        &self,
        community: CommunityId,
        pubkey: &[u8],
    ) -> Result<bool> {
        delete_webhook(&self.pool, community, pubkey).await
    }

    /// MAXPLAYER: enabled, admitted webhooks among `candidates` subscribed to `event` in `team`.
    #[datastore_span(name = "maxplayer_webhook_recipients", system = "postgresql")]
    pub async fn maxplayer_webhook_recipients(
        &self,
        community: CommunityId,
        candidates: &[Vec<u8>],
        event: &str,
        team: Option<Uuid>,
        admission: DeliveryAdmission,
    ) -> Result<Vec<Recipient>> {
        subscribed_recipients(&self.pool, community, candidates, event, team, admission).await
    }

    /// MAXPLAYER: queue webhook deliveries.
    #[datastore_span(name = "maxplayer_enqueue_webhook_deliveries", system = "postgresql")]
    pub async fn maxplayer_enqueue_webhook_deliveries(
        &self,
        community: CommunityId,
        deliveries: &[NewDelivery],
    ) -> Result<()> {
        enqueue_deliveries(&self.pool, community, deliveries).await
    }

    /// MAXPLAYER: communities with a due webhook delivery.
    #[datastore_span(name = "maxplayer_due_webhook_communities", system = "postgresql")]
    pub async fn maxplayer_due_webhook_communities(
        &self,
        after: Option<CommunityId>,
    ) -> Result<Vec<CommunityId>> {
        due_delivery_communities(&self.pool, after).await
    }

    /// MAXPLAYER: claim due webhook deliveries of one community.
    #[datastore_span(name = "maxplayer_claim_webhook_deliveries", system = "postgresql")]
    pub async fn maxplayer_claim_webhook_deliveries(
        &self,
        community: CommunityId,
        limit: i64,
        lease_until: DateTime<Utc>,
        admission: DeliveryAdmission,
    ) -> Result<Vec<ClaimedDelivery>> {
        claim_due_deliveries(&self.pool, community, limit, lease_until, admission).await
    }

    /// MAXPLAYER: record a webhook delivery's outcome.
    #[datastore_span(name = "maxplayer_finish_webhook_delivery", system = "postgresql")]
    pub async fn maxplayer_finish_webhook_delivery(
        &self,
        delivery: &ClaimedDelivery,
        outcome: &DeliveryOutcome,
    ) -> Result<bool> {
        finish_delivery(&self.pool, delivery, outcome).await
    }

    /// MAXPLAYER: communities with webhook rows to prune.
    #[datastore_span(name = "maxplayer_prunable_webhook_communities", system = "postgresql")]
    pub async fn maxplayer_prunable_webhook_communities(
        &self,
        after: Option<CommunityId>,
    ) -> Result<Vec<CommunityId>> {
        prunable_communities(&self.pool, after).await
    }

    /// MAXPLAYER: count a `claude-routine` fire against the registration's rolling cap.
    #[datastore_span(name = "maxplayer_reserve_routine_fire", system = "postgresql")]
    #[allow(clippy::too_many_arguments)]
    pub async fn maxplayer_reserve_routine_fire(
        &self,
        community: CommunityId,
        pubkey: &[u8],
        name: &str,
        now: DateTime<Utc>,
        cap: usize,
        window: TimeDelta,
        enforce: bool,
    ) -> Result<FireSlot> {
        reserve_routine_fire(&self.pool, community, pubkey, name, now, cap, window, enforce).await
    }

    /// MAXPLAYER: give back a reserved `claude-routine` fire that started no session.
    #[datastore_span(name = "maxplayer_release_routine_fire", system = "postgresql")]
    pub async fn maxplayer_release_routine_fire(
        &self,
        community: CommunityId,
        pubkey: &[u8],
        name: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        release_routine_fire(&self.pool, community, pubkey, name, at).await
    }

    /// MAXPLAYER: prune one batch of old delivered/failed webhook rows.
    #[datastore_span(name = "maxplayer_prune_webhook_outbox", system = "postgresql")]
    pub async fn maxplayer_prune_webhook_outbox(&self, community: CommunityId) -> Result<u64> {
        prune_outbox(&self.pool, community).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rolling-window rule on its own: the cap, the slot time, the deferral and a
    /// test fire.
    #[test]
    fn next_fire_slot_counts_a_rolling_window() {
        let now = Utc::now();
        let hour = TimeDelta::hours(1);
        let ago = |m: i64| now - TimeDelta::minutes(m);
        // Old fires fall out; room left: now is added, oldest first.
        assert_eq!(
            next_fire_slot(&[ago(30), ago(90), ago(5)], None, now, 3, hour, true),
            Ok(vec![ago(30), ago(5), now])
        );
        // Full: the next slot opens when the oldest of the last `cap` leaves the window.
        assert_eq!(
            next_fire_slot(&[ago(10), ago(50), ago(30)], None, now, 3, hour, true),
            Err(FireSlot::Full(ago(50) + hour))
        );
        assert_eq!(
            next_fire_slot(
                &[ago(10), ago(50), ago(30), ago(20)],
                None,
                now,
                3,
                hour,
                true
            ),
            Err(FireSlot::Full(ago(30) + hour)),
            "over the cap (test fires): the slot waits for enough to leave"
        );
        // A fire exactly one window old has left it.
        assert!(next_fire_slot(&[ago(60), ago(1), ago(2)], None, now, 3, hour, true).is_ok());
        // A deferral holds until it ends; a past one does not.
        let later = now + TimeDelta::minutes(5);
        assert_eq!(
            next_fire_slot(&[], Some(later), now, 3, hour, true),
            Err(FireSlot::Deferred(later))
        );
        assert!(next_fire_slot(&[], Some(ago(1)), now, 3, hour, true).is_ok());
        // A test fire is counted regardless.
        assert_eq!(
            next_fire_slot(
                &[ago(10), ago(50), ago(30)],
                Some(later),
                now,
                3,
                hour,
                false
            )
            .map(|f| f.len()),
            Ok(4)
        );
        // The thirtieth fire of an hour fits, the thirty-first waits.
        let thirty: Vec<_> = (0..30).map(|m| ago(59 - m)).collect();
        assert_eq!(
            next_fire_slot(&thirty[..29], None, now, 30, hour, true).map(|f| f.len()),
            Ok(30)
        );
        assert_eq!(
            next_fire_slot(&thirty, None, now, 30, hour, true),
            Err(FireSlot::Full(ago(59) + hour))
        );
    }
}
