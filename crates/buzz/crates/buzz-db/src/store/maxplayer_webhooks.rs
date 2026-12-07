//! MAXPLAYER: outgoing agent webhooks (maxplayerai `docs/specs/outgoing-webhooks.md`).
//!
//! One registration per (community, agent pubkey) in `maxplayer_agent_webhooks`, and a
//! durable delivery outbox in `maxplayer_webhook_outbox`. Every write goes through
//! community admission. Secrets are stored only as the relay's NIP-44 ciphertext;
//! this module never sees plaintext.

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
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
/// Most queued (pending or sending) deliveries per agent; further pings are dropped
/// until the queue drains. A `team.message` that folds into a queued ping is still taken.
pub const MAX_QUEUED_PER_AGENT: i64 = 200;

/// A stored registration. `secret_enc` / `prev_secret_enc` are ciphertext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookRecord {
    /// Agent pubkey (32 bytes).
    pub pubkey: Vec<u8>,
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
}

/// What `set` changes. `secret_enc: None` keeps the stored secret; a new
/// registration then takes `fallback_secret_enc`.
#[derive(Debug, Clone)]
pub struct WebhookSet<'a> {
    /// Delivery URL.
    pub url: &'a str,
    /// Subscribed event names.
    pub events: &'a [String],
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
}

fn row_to_record(row: sqlx::postgres::PgRow) -> Result<WebhookRecord> {
    Ok(WebhookRecord {
        pubkey: row.try_get("pubkey")?,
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
    })
}

const SELECT_RECORD: &str = "SELECT pubkey, url, events, secret_enc, prev_secret_enc, \
     prev_secret_until, enabled, disabled_at, last_delivery_at, last_status, last_error, \
     consecutive_failures, generation, created_at, updated_at \
     FROM maxplayer_agent_webhooks WHERE community_id = $1 AND pubkey = $2";

// One statement, so a concurrent create or delete cannot split the decision:
// `$5` is an explicit new secret, `$6` the secret for a row this creates.
// `created` is true when the row was inserted (xmax = 0).
const UPSERT_RECORD: &str = r#"
    INSERT INTO maxplayer_agent_webhooks (community_id, pubkey, url, events, secret_enc)
    VALUES ($1, $2, $3, $4, COALESCE($5::text, $6::text))
    ON CONFLICT (community_id, pubkey) DO UPDATE SET
        url = EXCLUDED.url,
        events = EXCLUDED.events,
        secret_enc = COALESCE($5::text, maxplayer_agent_webhooks.secret_enc),
        prev_secret_enc = CASE WHEN $5::text IS NULL THEN maxplayer_agent_webhooks.prev_secret_enc END,
        prev_secret_until = CASE WHEN $5::text IS NULL THEN maxplayer_agent_webhooks.prev_secret_until END,
        enabled = TRUE,
        disabled_at = NULL,
        last_error = NULL,
        consecutive_failures = 0,
        first_failure_at = NULL,
        generation = maxplayer_agent_webhooks.generation + 1,
        updated_at = now()
    RETURNING pubkey, url, events, secret_enc, prev_secret_enc, prev_secret_until, enabled,
        disabled_at, last_delivery_at, last_status, last_error, consecutive_failures, generation,
        created_at, updated_at, (xmax = 0) AS created
"#;

async fn read_conn(
    pool: &PgPool,
    operation: crate::observability::WriterOperation,
) -> Result<sqlx::pool::PoolConnection<sqlx::Postgres>> {
    Ok(crate::observability::acquire_writer(pool, operation).await?)
}

/// Read one agent's registration.
pub async fn get_webhook(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
) -> Result<Option<WebhookRecord>> {
    let mut conn = read_conn(pool, crate::observability::WriterOperation::Authorization).await?;
    let row = sqlx::query(SELECT_RECORD)
        .bind(community.as_uuid())
        .bind(pubkey)
        .fetch_optional(&mut *conn)
        .await?;
    row.map(row_to_record).transpose()
}

/// Create or update a registration. Any change re-enables a disabled webhook,
/// clears its failure state and bumps the generation, which cancels deliveries
/// queued for the old one. A new secret drops any rotation grace secret.
/// A registration this creates takes `secret_enc`, else `fallback_secret_enc`
/// (one of them is required then). Returns the record and whether it was created.
pub async fn set_webhook(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
    set: WebhookSet<'_>,
) -> Result<(WebhookRecord, bool)> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    // Postgres checks NOT NULL on the proposed INSERT row before ON CONFLICT, so the
    // inserted secret is never NULL when a fallback is given, even for an update.
    let row = sqlx::query(UPSERT_RECORD)
        .bind(community.as_uuid())
        .bind(pubkey)
        .bind(set.url)
        .bind(set.events)
        .bind(set.secret_enc)
        .bind(set.fallback_secret_enc)
        .fetch_one(tx.conn())
        .await?;
    tx.commit().await?;
    let created: bool = row.try_get("created")?;
    Ok((row_to_record(row)?, created))
}

/// Replace the secret, keeping the old one valid until `prev_until` (or not at
/// all when `None`). Returns `false` when the agent has no registration.
pub async fn rotate_webhook_secret(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &[u8],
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
        WHERE community_id = $1 AND pubkey = $2
        "#,
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .bind(secret_enc)
    .bind(prev_until)
    .execute(tx.conn())
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(updated == 1)
}

/// Remove a registration and every queued delivery for it.
pub async fn delete_webhook(pool: &PgPool, community: CommunityId, pubkey: &[u8]) -> Result<bool> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    sqlx::query("DELETE FROM maxplayer_webhook_outbox WHERE community_id = $1 AND pubkey = $2")
        .bind(community.as_uuid())
        .bind(pubkey)
        .execute(tx.conn())
        .await?;
    let deleted =
        sqlx::query("DELETE FROM maxplayer_agent_webhooks WHERE community_id = $1 AND pubkey = $2")
            .bind(community.as_uuid())
            .bind(pubkey)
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

/// Enabled registrations among `candidates` subscribed to `event` whose agent still
/// passes `admission`.
pub async fn subscribed_recipients(
    pool: &PgPool,
    community: CommunityId,
    candidates: &[Vec<u8>],
    event: &str,
    admission: DeliveryAdmission,
) -> Result<Vec<Recipient>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = read_conn(pool, crate::observability::WriterOperation::Maintenance).await?;
    let sql = format!(
        "SELECT w.pubkey, w.generation FROM maxplayer_agent_webhooks w \
         WHERE w.community_id = $1 AND w.enabled AND w.pubkey = ANY($2) AND $3 = ANY(w.events) \
           AND {} \
         ORDER BY w.pubkey",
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
        .fetch_all(&mut *conn)
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok(Recipient {
                pubkey: row.try_get("pubkey")?,
                generation: row.try_get("generation")?,
            })
        })
        .collect()
}

// A fold takes the newest message's id, actor and time, keeps the queued ping's own
// `id` and due time, and counts itself in `coalesced`. A new row is inserted only while
// the agent has fewer than `$9` queued deliveries; a fold is always taken.
const ENQUEUE_MESSAGE: &str = r#"
    INSERT INTO maxplayer_webhook_outbox
        (community_id, id, pubkey, generation, event, team, payload, next_attempt_at)
    SELECT $1::uuid, $2::text, $3::bytea, $4::bigint, $5::text, $6::uuid, $7::jsonb, $8::timestamptz
    WHERE (SELECT count(*) FROM maxplayer_webhook_outbox q
           WHERE q.community_id = $1 AND q.pubkey = $3
             AND q.state IN ('pending', 'sending')) < $9
       OR EXISTS (SELECT 1 FROM maxplayer_webhook_outbox q
           WHERE q.community_id = $1 AND q.pubkey = $3 AND q.team = $6
             AND q.state = 'pending' AND q.event = 'team.message' AND q.coalescing)
    ON CONFLICT (community_id, pubkey, team)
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
        (community_id, id, pubkey, generation, event, team, payload, next_attempt_at)
    SELECT $1::uuid, $2::text, $3::bytea, $4::bigint, $5::text, $6::uuid, $7::jsonb, $8::timestamptz
    WHERE (SELECT count(*) FROM maxplayer_webhook_outbox q
           WHERE q.community_id = $1 AND q.pubkey = $3
             AND q.state IN ('pending', 'sending')) < $9
    ON CONFLICT DO NOTHING
"#;

/// Queue deliveries. A `team.message` for an (agent, team) that already has a
/// never-claimed pending delivery is folded into it: the queued ping takes the
/// newest `message_id`, `actor` and `created_at`, counts the fold in `coalesced`
/// and keeps its due time, so a burst wakes the agent once. An agent with
/// [`MAX_QUEUED_PER_AGENT`] queued deliveries gets no new rows until they drain.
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
            .bind(MAX_QUEUED_PER_AGENT)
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
                 AND w.enabled AND w.generation = o.generation AND {})",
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
           AND w.community_id = o.community_id AND w.pubkey = o.pubkey \
           AND w.enabled AND w.generation = o.generation AND {} \
         RETURNING o.id, o.pubkey, o.generation, o.event, o.payload, o.attempts, \
                   w.url, w.secret_enc, w.prev_secret_enc, w.prev_secret_until",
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
                generation: row.try_get("generation")?,
                event: row.try_get("event")?,
                payload: row.try_get("payload")?,
                attempt: row.try_get("attempts")?,
                lease_until,
                url: row.try_get("url")?,
                secret_enc: row.try_get("secret_enc")?,
                prev_secret_enc: row.try_get("prev_secret_enc")?,
                prev_secret_until: row.try_get("prev_secret_until")?,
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
    WHERE community_id = $1 AND pubkey = $2 AND generation = $7
    RETURNING enabled
"#;

// A failed attempt that will be retried shows in the health but does not count yet.
const RETRY_HEALTH: &str = r#"
    UPDATE maxplayer_agent_webhooks SET
        last_delivery_at = now(), last_status = $3, last_error = $4
    WHERE community_id = $1 AND pubkey = $2 AND generation = $5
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
        DeliveryOutcome::Deferred { at } => ("pending", Some(*at), 1),
    };
    let held = sqlx::query(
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
    .rows_affected();
    let mut disabled = false;
    if held == 1 {
        match outcome {
            DeliveryOutcome::Deferred { .. } => {}
            DeliveryOutcome::Delivered { status } => {
                sqlx::query(
                    r#"
                    UPDATE maxplayer_agent_webhooks SET
                        last_delivery_at = now(), last_status = $3, last_error = NULL,
                        consecutive_failures = 0, first_failure_at = NULL
                    WHERE community_id = $1 AND pubkey = $2 AND generation = $4
                    "#,
                )
                .bind(delivery.community.as_uuid())
                .bind(&delivery.pubkey)
                .bind(*status)
                .bind(delivery.generation)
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

impl Db {
    /// MAXPLAYER: read an agent's webhook registration.
    #[datastore_span(name = "maxplayer_get_webhook", system = "postgresql")]
    pub async fn maxplayer_get_webhook(
        &self,
        community: CommunityId,
        pubkey: &[u8],
    ) -> Result<Option<WebhookRecord>> {
        get_webhook(&self.pool, community, pubkey).await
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

    /// MAXPLAYER: enabled, admitted registrations among `candidates` subscribed to `event`.
    #[datastore_span(name = "maxplayer_webhook_recipients", system = "postgresql")]
    pub async fn maxplayer_webhook_recipients(
        &self,
        community: CommunityId,
        candidates: &[Vec<u8>],
        event: &str,
        admission: DeliveryAdmission,
    ) -> Result<Vec<Recipient>> {
        subscribed_recipients(&self.pool, community, candidates, event, admission).await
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

    /// MAXPLAYER: prune one batch of old delivered/failed webhook rows.
    #[datastore_span(name = "maxplayer_prune_webhook_outbox", system = "postgresql")]
    pub async fn maxplayer_prune_webhook_outbox(&self, community: CommunityId) -> Result<u64> {
        prune_outbox(&self.pool, community).await
    }
}
