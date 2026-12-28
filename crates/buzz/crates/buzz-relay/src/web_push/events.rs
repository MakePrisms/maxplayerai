//! Browser-only push. The post-commit path passes IDs, never messages, and
//! never waits for storage, provider I/O, or space in the feed.

use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::Result;
use buzz_core::{CommunityId, StoredEvent};
use chrono::{DateTime, Utc};
use sqlx::{postgres::PgPoolOptions, PgPool};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::transport::Outcome;
use crate::{handlers::req::event_visible_to_reader, state::AppState};

const PAGE: i64 = 128;
const TTL: i64 = 600;
const CONCURRENCY: usize = 4;

struct Commit {
    community: CommunityId,
    id: [u8; 32],
    created_at: DateTime<Utc>,
}

// One relay per process. An absent sender (disabled, starting up, shutting
// down) deliberately means no work; we never replay history on startup.
static FEED: RwLock<Option<mpsc::Sender<Commit>>> = RwLock::new(None);

pub(crate) fn post_commit(community: CommunityId, event_id: &[u8], created_at: DateTime<Utc>) {
    let Ok(id) = event_id.try_into() else { return };
    let Ok(feed) = FEED.try_read() else {
        dropped("busy");
        return;
    };
    if let Some(sender) = feed.as_ref() {
        submit(
            sender,
            Commit {
                community,
                id,
                created_at,
            },
        );
    }
}

fn submit(sender: &mpsc::Sender<Commit>, job: Commit) {
    match sender.try_send(job) {
        Ok(()) => (),
        Err(mpsc::error::TrySendError::Full(_)) => dropped("full"),
        Err(mpsc::error::TrySendError::Closed(_)) => dropped("closed"),
    }
}

fn dropped(reason: &'static str) {
    metrics::counter!("buzz_web_push_drops_total", "reason" => reason).increment(1);
}

pub(crate) async fn run(state: Arc<AppState>) {
    let enabled = super::enabled();
    // The serving pool must not compete with push for slots on a busy relay.
    let pool = PgPoolOptions::new()
        .min_connections(0)
        .max_connections(CONCURRENCY as u32 + 1)
        .acquire_timeout(Duration::from_secs(3))
        .connect_lazy_with(
            (*state.db.pool().connect_options())
                .clone()
                .application_name("buzz-web-push"),
        );
    if !enabled {
        // Rollback discards durable pending sends, not device preferences.
        if cleanup(&pool, true).await.is_err() {
            dropped("cleanup");
        }
        return;
    }
    let (sender, mut receiver) = mpsc::channel(256);
    *FEED.write().expect("web push feed") = Some(sender);
    let workers = futures_util::future::join_all((0..CONCURRENCY).map(|_| worker(&state, &pool)));
    let matcher = async {
        while let Some(job) = receiver.recv().await {
            match tokio::time::timeout(Duration::from_secs(10), enqueue(&state, &pool, job)).await {
                Ok(Ok(())) => (),
                Ok(Err(_)) => dropped("matcher"),
                Err(_) => dropped("timeout"),
            }
        }
    };
    let janitor = async {
        loop {
            if cleanup(&pool, false).await.is_err() {
                dropped("cleanup");
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    };
    tokio::select! {
        _ = state.push_cancel.cancelled() => (),
        _ = matcher => (),
        _ = workers => (),
        _ = janitor => (),
    }
    *FEED.write().expect("web push feed") = None;
    metrics::counter!("buzz_web_push_drops_total", "reason" => "shutdown")
        .increment(receiver.len() as u64);
}

fn team_of(message: &StoredEvent) -> Option<Uuid> {
    let team = message.channel_id?;
    let mut tags = message.event.tags.iter().filter(|t| t.as_slice()[0] == "h");
    (message.event.kind.as_u16() == 9
        && tags.next()?.content()? == team.to_string()
        && tags.next().is_none())
    .then_some(team)
}

fn reply_id(message: &StoredEvent) -> Option<[u8; 32]> {
    let mut replies = message.event.tags.iter().filter(
        |t| matches!(t.as_slice(), [name, _, _, marker, ..] if name == "e" && marker == "reply"),
    );
    let mut id = [0; 32];
    hex::decode_to_slice(replies.next()?.content()?, &mut id).ok()?;
    replies.next().is_none().then_some(id)
}

struct Message {
    event: StoredEvent,
    parent: Option<StoredEvent>,
    team: Uuid,
}

impl Message {
    async fn load(pool: &PgPool, community: CommunityId, id: &[u8]) -> Result<Option<Self>> {
        let Some(event) = buzz_db::event::get_event_by_id(pool, community, id).await? else {
            return Ok(None);
        };
        let Some(team) = team_of(&event) else {
            return Ok(None);
        };
        let parent = match reply_id(&event) {
            Some(parent) => buzz_db::event::get_event_by_id(pool, community, &parent).await?,
            None => None,
        };
        Ok(Some(Self {
            event,
            parent,
            team,
        }))
    }

    fn reason(&self, owner: &[u8], mode: &str) -> Option<&'static str> {
        let event = &self.event.event;
        if !matches!(mode, "mentions" | "all")
            || event.pubkey.as_bytes().as_slice() == owner
            || !event_visible_to_reader(event, owner)
        {
            return None;
        }
        let reader = hex::encode(owner);
        if event.tags.iter().any(|tag| {
            tag.as_slice()[0] == "p"
                && tag.content() == Some(reader.as_str())
                && !buzz_core::filter::is_workflow_owner_attribution(event, tag)
        }) {
            return Some("mention");
        }
        if self.parent.as_ref().is_some_and(|parent| {
            team_of(parent) == Some(self.team)
                && parent.received_at <= self.event.received_at
                && parent.event.pubkey.as_bytes().as_slice() == owner
                && event_visible_to_reader(&parent.event, owner)
        }) {
            return Some("reply");
        }
        (mode == "all").then_some("message")
    }
}

#[derive(sqlx::FromRow)]
struct Candidate {
    generation: Uuid,
    owner: Vec<u8>,
    mode: String,
    sealed: Option<String>,
    preview_team: Option<String>,
    preview_sender: Option<String>,
    focused: bool,
}

// Same checks at match, dispatch and every retry. A re-add preserves
// joined_at but advances last_rejoined_at. The old binding is invalid even
// if removal and rejoin both happen between janitor passes.
async fn candidates(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    community: Uuid,
    message: &Message,
    after: Option<Uuid>,
    exact: Option<Uuid>,
) -> Result<Vec<Candidate>> {
    Ok(sqlx::query_as(
        "SELECT d.generation,d.owner,t.mode,
                CASE WHEN $5::uuid IS NOT NULL AND d.previews THEN c.name END AS preview_team,
                CASE WHEN $5::uuid IS NOT NULL AND d.previews THEN
                    (SELECT display_name FROM users WHERE community_id=t.community_id
                     AND pubkey=$9 AND deactivated_at IS NULL) END AS preview_sender,
                CASE WHEN $5::uuid IS NOT NULL THEN d.sealed END AS sealed,
                COALESCE(d.focus_team=t.team AND d.focus_until>clock_timestamp(),false) AS focused
         FROM web_push_teams t
         JOIN web_push_devices d USING (community_id,generation,owner)
         JOIN channels c ON c.community_id=t.community_id AND c.id=t.team
         JOIN channel_members m ON m.community_id=t.community_id AND m.channel_id=t.team AND m.pubkey=t.owner
         JOIN communities r ON r.id=t.community_id
         WHERE t.community_id=$1 AND t.team=$2 AND t.updated_at<=$3 AND d.created_at<=$3
           AND ($4::uuid IS NULL OR t.generation>$4) AND ($5::uuid IS NULL OR t.generation=$5)
           AND d.active AND t.mode IN ('mentions','all')
           AND c.visibility='private' AND c.channel_type='stream' AND c.ttl_seconds IS NULL
           AND c.archived_at IS NULL AND c.deleted_at IS NULL
           AND m.removed_at IS NULL AND m.joined_at<=t.updated_at AND (m.last_rejoined_at IS NULL OR m.last_rejoined_at<=t.updated_at)
           AND r.archived_at IS NULL AND r.deletion_state='active' AND NOT r.requires_nip_fi
           AND NOT EXISTS (SELECT 1 FROM community_bans b WHERE b.community_id=t.community_id
               AND b.pubkey=t.owner AND b.banned AND (b.ban_expires_at IS NULL OR b.ban_expires_at>now()))
           AND (NOT $6 OR EXISTS (SELECT 1 FROM pubkey_allowlist a
               WHERE a.community_id=t.community_id AND a.pubkey=t.owner))
           AND (NOT $7 OR EXISTS (SELECT 1 FROM relay_members l
               WHERE l.community_id=t.community_id AND l.pubkey=encode(t.owner,'hex')))
         ORDER BY t.generation LIMIT $8 FOR SHARE OF d,t")
        .bind(community).bind(message.team).bind(message.event.received_at)
        .bind(after).bind(exact)
        .bind(state.config.pubkey_allowlist_enabled).bind(state.config.require_relay_membership)
        .bind(PAGE).bind(message.event.event.pubkey.as_bytes().as_slice()).fetch_all(conn).await?)
}

async fn enqueue(state: &AppState, pool: &PgPool, job: Commit) -> Result<()> {
    let community = *job.community.as_uuid();
    // Prune monthly partitions by signed time; only the server receipt
    // timestamp determines freshness and whether preferences already existed.
    let received: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT received_at FROM events WHERE community_id=$1 AND id=$2 AND created_at=$3
         AND deleted_at IS NULL AND kind=9 AND channel_id IS NOT NULL
         AND received_at>now()-interval '10 minutes'",
    )
    .bind(community)
    .bind(job.id.as_slice())
    .bind(job.created_at)
    .fetch_optional(pool)
    .await?;
    let Some(received) = received else {
        return Ok(());
    };
    let Some(message) = Message::load(pool, job.community, &job.id).await? else {
        return Ok(());
    };
    if message.event.event.pubkey == state.relay_keypair.public_key()
        || message.event.received_at != received
        || message.event.event.created_at.as_secs() as i64 != job.created_at.timestamp()
    {
        return Ok(());
    }
    let mut cursor = None;
    loop {
        let mut tx = buzz_db::begin_web_push(pool, community).await?;
        let page = candidates(state, tx.conn(), community, &message, cursor, None).await?;
        cursor = page.last().map(|d| d.generation);
        let mut generations = Vec::new();
        let mut owners = Vec::new();
        let mut reasons = Vec::new();
        for device in &page {
            if let Some(reason) = message.reason(&device.owner, &device.mode) {
                generations.push(device.generation);
                owners.push(device.owner.as_slice());
                reasons.push(reason);
            }
        }
        if !generations.is_empty() {
            sqlx::query(
                "INSERT INTO web_push_outbox
                 (community_id,generation,owner,event_id,team,reason,received_at,due,done,attempts)
                 SELECT $1,generation,owner,$2,$3,reason,$4,$4::timestamptz+interval '5 seconds',false,0
                 FROM unnest($5::uuid[],$6::bytea[],$7::text[]) AS batch(generation,owner,reason)
                 ON CONFLICT DO NOTHING")
                .bind(community).bind(job.id.as_slice()).bind(message.team).bind(received)
                .bind(generations).bind(owners).bind(reasons).execute(tx.conn()).await?;
        }
        tx.commit().await?;
        if page.len() < PAGE as usize {
            return Ok(());
        }
    }
}

#[derive(sqlx::FromRow)]
struct Job {
    community_id: Uuid,
    generation: Uuid,
    event_id: Vec<u8>,
    team: Uuid,
    owner: Vec<u8>,
    received_at: DateTime<Utc>,
    attempts: i32,
    reason: String,
}

// The short transaction locks the device before choosing the burst so a
// second process can't split it. No lock, transaction or connection travels
// to the provider. On crash, due becomes eligible again; attempts fences
// delayed completions from a previous claimant.
async fn claim(pool: &PgPool) -> Result<Option<Job>> {
    let community: Option<Uuid> = sqlx::query_scalar(
        "SELECT q.community_id FROM web_push_outbox q
         JOIN communities c ON c.id=q.community_id
         WHERE NOT q.done AND q.due<=now() AND q.received_at>now()-interval '10 minutes'
           AND c.deletion_state='active' AND c.archived_at IS NULL
         ORDER BY q.due LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    let Some(community) = community else {
        return Ok(None);
    };
    claim_in(pool, community).await
}

async fn claim_in(pool: &PgPool, community: Uuid) -> Result<Option<Job>> {
    let mut tx = buzz_db::begin_web_push(pool, community).await?;
    let first: Option<(Uuid, Uuid, DateTime<Utc>, i32)> = sqlx::query_as(
        "SELECT q.generation,q.team,q.received_at,q.attempts FROM web_push_outbox q
         JOIN web_push_devices d USING(community_id,generation,owner)
         WHERE q.community_id=$1 AND NOT q.done AND q.due<=now()
           AND q.received_at>now()-interval '10 minutes'
         ORDER BY q.due LIMIT 1 FOR UPDATE OF d,q SKIP LOCKED",
    )
    .bind(community)
    .fetch_optional(tx.conn())
    .await?;
    let Some((generation, team, start, attempts)) = first else {
        tx.commit().await?;
        return Ok(None);
    };
    // Fresh bursts start at the first message's receipt, not the poll tick.
    // Retries have already been coalesced: never absorb a future Retry-After.
    let job = sqlx::query_as::<_, Job>(
        "WITH burst AS (
             SELECT event_id,reason,received_at FROM web_push_outbox
             WHERE community_id=$1 AND generation=$2 AND team=$3 AND NOT done
               AND received_at>=$4 AND received_at<$4::timestamptz+interval '5 seconds'
               AND attempts=$5 AND ($5=0 OR (received_at=$4 AND due<=now()))
         ), winner AS (
             SELECT event_id FROM burst
             ORDER BY CASE reason WHEN 'mention' THEN 1 WHEN 'reply' THEN 2 ELSE 3 END,
                      received_at DESC,event_id LIMIT 1
         ), claimed AS (
             UPDATE web_push_outbox q SET due=now()+interval '45 seconds',
                    attempts=q.attempts+1,done=(q.event_id<>winner.event_id)
             FROM winner WHERE q.community_id=$1 AND q.generation=$2
               AND q.event_id IN (SELECT event_id FROM burst)
             RETURNING q.*
         ) SELECT * FROM claimed WHERE NOT done",
    )
    .bind(community)
    .bind(generation)
    .bind(team)
    .bind(start)
    .bind(attempts)
    .fetch_optional(tx.conn())
    .await?;
    tx.commit().await?;
    Ok(job)
}

async fn worker(state: &AppState, pool: &PgPool) {
    loop {
        match claim(pool).await {
            Ok(Some(job)) => {
                if tokio::time::timeout(Duration::from_secs(35), dispatch(state, pool, &job))
                    .await
                    .is_ok_and(|result| result.is_ok())
                {
                    continue;
                }
                dropped("dispatch_error");
            }
            Ok(None) => (),
            Err(_) => dropped("claim_error"),
        }
        tokio::time::sleep(Duration::from_millis(750)).await;
    }
}

// Keep the encrypted payload below the transport limit even after JSON escaping.
// Collapse line breaks and remove directional overrides from all member-supplied text.
fn snippet(value: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut space = false;
    let mut count = 0;
    for ch in value.chars() {
        if ch.is_whitespace() || ch.is_control() {
            space = !out.is_empty();
            continue;
        }
        if matches!(ch, '\u{061c}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
        {
            continue;
        }
        if count + usize::from(space) >= limit {
            out.push('…');
            break;
        }
        if space {
            out.push(' ');
            count += 1;
            space = false;
        }
        out.push(ch);
        count += 1;
    }
    out
}

struct Delivery {
    sealed: String,
    payload: serde_json::Value,
}

async fn authorize(state: &AppState, pool: &PgPool, job: &Job) -> Result<Option<Delivery>> {
    let community = CommunityId::from_uuid(job.community_id);
    let Some(message) = Message::load(pool, community, &job.event_id).await? else {
        return Ok(None);
    };
    if message.event.event.pubkey == state.relay_keypair.public_key()
        || message.event.received_at != job.received_at
        || job.team != message.team
    {
        return Ok(None);
    }
    let mut tx = buzz_db::begin_web_push(pool, job.community_id).await?;
    let Some(device) = candidates(
        state,
        tx.conn(),
        job.community_id,
        &message,
        None,
        Some(job.generation),
    )
    .await?
    .pop() else {
        return Ok(None);
    };
    tx.commit().await?;
    if device.owner != job.owner
        || message.reason(&device.owner, &device.mode) != Some(job.reason.as_str())
    {
        return Ok(None);
    }
    if device.focused {
        metrics::counter!("buzz_web_push_suppressed_total").increment(1);
        return Ok(None);
    }
    let Some(sealed) = device.sealed else {
        return Ok(None);
    };
    let mut payload = serde_json::json!({
        "v":1, "generation":job.generation, "team":job.team,
        "reason":job.reason, "event":hex::encode(&job.event_id)
    });
    if let Some(team) = device.preview_team {
        let event = &message.event.event;
        let sender = snippet(device.preview_sender.as_deref().unwrap_or_default(), 32);
        payload["preview"] = serde_json::json!({
            "team": snippet(&team, 48),
            "sender": if sender.is_empty() { event.pubkey.to_hex()[..8].to_owned() } else { sender },
            "text": snippet(&event.content, 120)
        });
    }
    Ok(Some(Delivery { sealed, payload }))
}

fn retry_delay(attempts: i32, minimum: u64, remaining: u32) -> Option<i32> {
    let base = 1_u64 << attempts.clamp(1, 6);
    let seconds = minimum
        .max(base)
        .saturating_add(rand::random_range(0..=base / 2));
    (seconds < u64::from(remaining)).then_some(seconds as i32)
}

fn remaining(received: DateTime<Utc>, now: DateTime<Utc>) -> u32 {
    (received + chrono::TimeDelta::seconds(TTL) - now)
        .num_seconds()
        .clamp(0, TTL) as u32
}

async fn dispatch(state: &AppState, pool: &PgPool, job: &Job) -> Result<()> {
    let age = (Utc::now() - job.received_at).num_milliseconds().max(0);
    metrics::histogram!("buzz_web_push_queue_seconds").record(age as f64 / 1000.0);
    let mut retry = None;
    if let Some(Delivery { sealed, payload }) = authorize(state, pool, job).await? {
        let ttl = remaining(job.received_at, Utc::now());
        if ttl > 0 && super::enabled() {
            let outcome = super::deliver(job.generation, &sealed, &payload, ttl).await;
            let status = match &outcome {
                Ok(Outcome::Accepted) => "accepted",
                Ok(Outcome::Rejected) => "rejected",
                Ok(Outcome::Retry(_)) => "retry",
                Ok(Outcome::Gone) => "gone",
                Err(_) => "error",
            };
            metrics::counter!("buzz_web_push_provider_total","status"=>status).increment(1);
            match outcome {
                Ok(Outcome::Gone) => {
                    return super::remove(pool, job.community_id, job.generation).await
                }
                Ok(Outcome::Accepted | Outcome::Rejected) => (),
                Ok(Outcome::Retry(seconds)) => {
                    retry = retry_delay(
                        job.attempts,
                        seconds,
                        remaining(job.received_at, Utc::now()),
                    );
                }
                Err(_) => {
                    // Subscription material errors are permanent; the
                    // transport maps transient I/O to Retry.
                    dropped("invalid_subscription");
                }
            }
        }
    }
    let mut tx = buzz_db::begin_web_push(pool, job.community_id).await?;
    sqlx::query(
        "UPDATE web_push_outbox SET done=($5::int IS NULL),
             due=now()+coalesce($5,0)*interval '1 second'
         WHERE community_id=$1 AND generation=$2 AND event_id=$3 AND attempts=$4 AND NOT done",
    )
    .bind(job.community_id)
    .bind(job.generation)
    .bind(&job.event_id)
    .bind(job.attempts)
    .bind(retry)
    .execute(tx.conn())
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn cleanup(pool: &PgPool, disabled: bool) -> Result<()> {
    let communities: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT t.community_id FROM web_push_teams t JOIN communities c ON c.id=t.community_id
         WHERE c.deletion_state='active' AND c.archived_at IS NULL
         UNION SELECT DISTINCT q.community_id FROM web_push_outbox q JOIN communities c ON c.id=q.community_id
         WHERE c.deletion_state='active' AND c.archived_at IS NULL
           AND ($1 OR q.received_at<=now()-interval '10 minutes')")
        .bind(disabled).fetch_all(pool).await?;
    for community in communities {
        let mut tx = buzz_db::begin_web_push(pool, community).await?;
        let missed: i64 = sqlx::query_scalar(
            "WITH expired AS (DELETE FROM web_push_outbox WHERE community_id=$1
               AND ($2 OR received_at<=now()-interval '10 minutes') RETURNING done) SELECT count(*) FROM expired WHERE NOT done")
            .bind(community).bind(disabled).fetch_one(tx.conn()).await?;
        sqlx::query(
            "DELETE FROM web_push_teams t WHERE t.community_id=$1 AND NOT EXISTS (
               SELECT 1 FROM channel_members m
               JOIN channels c ON c.community_id=m.community_id AND c.id=m.channel_id
               WHERE m.community_id=t.community_id AND m.channel_id=t.team AND m.pubkey=t.owner
                 AND m.removed_at IS NULL AND m.joined_at<=t.updated_at AND (m.last_rejoined_at IS NULL OR m.last_rejoined_at<=t.updated_at)
                 AND c.deleted_at IS NULL AND c.archived_at IS NULL
                 AND c.visibility='private' AND c.channel_type='stream' AND c.ttl_seconds IS NULL)")
            .bind(community).execute(tx.conn()).await?;
        tx.commit().await?;
        if missed > 0 {
            metrics::counter!("buzz_web_push_expired_total").increment(missed as u64);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    fn post(author: &Keys, team: Uuid, extra: Vec<Tag>) -> StoredEvent {
        let event = EventBuilder::new(Kind::Custom(9), "@reader")
            .tags(
                [Tag::parse(["h", &team.to_string()]).unwrap()]
                    .into_iter()
                    .chain(extra),
            )
            .sign_with_keys(author)
            .unwrap();
        StoredEvent::new(event, Some(team))
    }

    #[test]
    fn preview_is_one_line_and_unicode_bounded() {
        assert_eq!(snippet("  hi\n\t\u{202e}you  ", 6), "hi you");
        assert_eq!(snippet("🐱🐱🐱", 2), "🐱🐱…");
        assert_eq!(snippet(" \t\n", 20), "");
    }

    #[test]
    fn signed_mentions_only_with_self_and_mute_excluded() {
        let author = Keys::generate();
        let reader = Keys::generate().public_key();
        let team = Uuid::new_v4();
        let mut msg = Message {
            event: post(&author, team, vec![]),
            parent: None,
            team,
        };
        assert_eq!(msg.reason(reader.as_bytes(), "mentions"), None);
        assert_eq!(msg.reason(reader.as_bytes(), "all"), Some("message"));
        msg.event = post(
            &author,
            team,
            vec![
                Tag::parse(["p", &reader.to_hex()]).unwrap(),
                Tag::parse(["p", &author.public_key().to_hex()]).unwrap(),
                Tag::parse(["expert", "example"]).unwrap(),
            ],
        );
        assert_eq!(msg.reason(reader.as_bytes(), "mentions"), Some("mention"));
        assert_eq!(msg.reason(reader.as_bytes(), "muted"), None);
        assert_eq!(msg.reason(author.public_key().as_bytes(), "all"), None);
    }

    #[test]
    fn single_direct_parent_in_the_same_team_and_mention_precedence() {
        let reader = Keys::generate();
        let author = Keys::generate();
        let team = Uuid::new_v4();
        let other = Uuid::new_v4();
        let parent = post(&reader, team, vec![]);
        let id = parent.event.id.to_hex();
        let root = Tag::parse(["e", &id, "", "root"]).unwrap();
        let reply = Tag::parse(["e", &id, "", "reply"]).unwrap();
        let second = Tag::parse(["e", &"01".repeat(32), "", "reply"]).unwrap();
        assert_eq!(reply_id(&post(&author, team, vec![root.clone()])), None);
        assert_eq!(
            reply_id(&post(&author, team, vec![reply.clone(), second])),
            None
        );
        let child = post(&author, team, vec![root, reply.clone()]);
        assert_eq!(reply_id(&child).as_ref(), Some(parent.event.id.as_bytes()));
        let mut msg = Message {
            event: child,
            parent: Some(parent),
            team,
        };
        let owner = reader.public_key();
        assert_eq!(msg.reason(owner.as_bytes(), "all"), Some("reply"));
        msg.event = post(
            &author,
            team,
            vec![reply, Tag::parse(["p", &owner.to_hex()]).unwrap()],
        );
        assert_eq!(msg.reason(owner.as_bytes(), "mentions"), Some("mention"));
        msg.parent = Some(post(&reader, other, vec![]));
        let forged = msg.parent.as_ref().unwrap().event.id.to_hex();
        msg.event = post(
            &author,
            team,
            vec![Tag::parse(["e", &forged, "", "reply"]).unwrap()],
        );
        assert_eq!(msg.reason(owner.as_bytes(), "mentions"), None);
        msg.parent = None;
        assert_eq!(msg.reason(owner.as_bytes(), "mentions"), None);
        let ambiguous = post(
            &reader,
            team,
            vec![Tag::parse(["h", &other.to_string()]).unwrap()],
        );
        assert_eq!(team_of(&ambiguous), None);
    }

    #[test]
    fn saturated_and_closed_feed_does_not_replace_or_block() {
        let (sender, mut receiver) = mpsc::channel(1);
        let job = |n| Commit {
            community: CommunityId::from_uuid(Uuid::new_v4()),
            id: [n; 32],
            created_at: Utc::now(),
        };
        submit(&sender, job(1));
        submit(&sender, job(2));
        assert_eq!(receiver.try_recv().unwrap().id, [1; 32]);
        assert!(receiver.try_recv().is_err());
        drop(receiver);
        submit(&sender, job(3));
    }

    #[test]
    fn remaining_ttl_and_provider_minimum_bound_retries() {
        let receipt = Utc::now();
        assert_eq!(remaining(receipt, receipt), 600);
        assert_eq!(
            remaining(receipt, receipt + chrono::TimeDelta::milliseconds(598_001)),
            1
        );
        assert_eq!(
            remaining(receipt, receipt + chrono::TimeDelta::seconds(600)),
            0
        );
        assert!(matches!(retry_delay(1, 30, 40), Some(30..=31)));
        assert_eq!(retry_delay(1, 30, 30), None);
        assert_eq!(retry_delay(i32::MAX, u64::MAX, 600), None);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn burst_claim_keeps_newest_mention_and_recovers_abandoned_lease() -> Result<()> {
        use crate::handlers::group_state_postgres_tests::{community, state};
        let state = state().await;
        let tenant = community(&state, "web-push-burst").await;
        let c = *tenant.community().as_uuid();
        let pool = state.db.pool();
        let generation = Uuid::new_v4();
        let team = Uuid::new_v4();
        let mut tx = buzz_db::begin_web_push(pool, c).await?;
        sqlx::query(
            "INSERT INTO web_push_devices
            (community_id,generation,installation,owner,endpoint_digest,sealed,active)
            VALUES ($1,$2,gen_random_uuid(),decode(repeat('aa',32),'hex'),'dummy','dummy',true)",
        )
        .bind(c)
        .bind(generation)
        .execute(tx.conn())
        .await?;
        sqlx::query("INSERT INTO web_push_outbox
            (community_id,generation,owner,event_id,team,reason,received_at,due)
            SELECT $1,$2,decode(repeat('aa',32),'hex'),decode(repeat('0'||n,32),'hex'),$3,
                reason,now()-interval '15 seconds'+n*interval '1 second',
                now()-interval '10 seconds'+n*interval '1 second'
            FROM (VALUES (1,'mention'),(2,'mention'),(3,'reply'),(4,'message')) AS fixture(n,reason)")
            .bind(c).bind(generation).bind(team).execute(tx.conn()).await?;
        tx.commit().await?;
        let first = claim_in(pool, c).await?.unwrap();
        assert_eq!(first.event_id, vec![2; 32]);
        assert_eq!(first.attempts, 1);
        assert!(claim_in(pool, c).await?.is_none());
        let mut tx = buzz_db::begin_web_push(pool, c).await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM web_push_outbox
            WHERE community_id=$1 AND generation=$2 AND done",
        )
        .bind(c)
        .bind(generation)
        .fetch_one(tx.conn())
        .await?;
        assert_eq!(count, 3);
        sqlx::query(
            "UPDATE web_push_outbox SET due=now()-interval '1 second'
            WHERE community_id=$1 AND generation=$2 AND NOT done",
        )
        .bind(c)
        .bind(generation)
        .execute(tx.conn())
        .await?;
        tx.commit().await?;
        let reclaimed = claim_in(pool, c).await?.unwrap();
        assert_eq!(first.event_id, reclaimed.event_id);
        assert_eq!(reclaimed.attempts, 2);
        super::super::remove(pool, c, generation).await?;
        Ok(())
    }
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn no_native_lease_duplicate_commit_focus_deletion_and_fast_rejoin() -> Result<()> {
        use crate::handlers::group_state_postgres_tests::{community, create_channel, state};
        use buzz_core::channel::MemberRole;
        let state = state().await;
        let tenant = community(&state, "web-push-matcher").await;
        let community = tenant.community();
        let c = *community.as_uuid();
        let pool = state.db.pool();
        let author = Keys::generate();
        let reader = Keys::generate().public_key();
        let team = create_channel(&state, &tenant, &author, &[&["visibility", "private"]]).await;
        let inviter = author.public_key();
        state
            .db
            .add_member(
                community,
                team,
                reader.as_bytes(),
                MemberRole::Member,
                Some(inviter.as_bytes()),
            )
            .await?;
        let generation = Uuid::new_v4();
        let mut tx = buzz_db::begin_web_push(pool, c).await?;
        sqlx::query(
            "INSERT INTO web_push_devices
            (community_id,generation,installation,owner,endpoint_digest,sealed,active)
            VALUES ($1,$2,gen_random_uuid(),$3,'dummy','dummy',true)",
        )
        .bind(c)
        .bind(generation)
        .bind(reader.as_bytes().as_slice())
        .execute(tx.conn())
        .await?;
        sqlx::query(
            "INSERT INTO web_push_teams(community_id,generation,owner,team) VALUES($1,$2,$3,$4)",
        )
        .bind(c)
        .bind(generation)
        .bind(reader.as_bytes().as_slice())
        .bind(team)
        .execute(tx.conn())
        .await?;
        tx.commit().await?;

        let mut jobs = Vec::new();
        for n in 0..2 {
            let event = post(
                &author,
                team,
                vec![
                    Tag::parse(["p", &reader.to_hex()]).unwrap(),
                    Tag::parse(["nonce", &n.to_string(), "0"]).unwrap(),
                ],
            )
            .event;
            buzz_db::event::insert_event(pool, community, &event, Some(team)).await?;
            for _ in 0..2 {
                enqueue(
                    &state,
                    pool,
                    Commit {
                        community,
                        id: *event.id.as_bytes(),
                        created_at: DateTime::from_timestamp(event.created_at.as_secs() as i64, 0)
                            .unwrap(),
                    },
                )
                .await?;
            }
            let job: Job = sqlx::query_as("SELECT * FROM web_push_outbox WHERE community_id=$1 AND generation=$2 AND event_id=$3")
                .bind(c).bind(generation).bind(event.id.as_bytes().as_slice()).fetch_one(pool).await?;
            assert_eq!(job.reason, "mention");
            let delivery = authorize(&state, pool, &job).await?.unwrap();
            assert_eq!(delivery.sealed, "dummy");
            assert!(delivery.payload.get("preview").is_none());
            jobs.push(job);
        }
        let mut tx = buzz_db::begin_web_push(pool, c).await?;
        sqlx::query(
            "UPDATE web_push_devices SET previews=true WHERE community_id=$1 AND generation=$2",
        )
        .bind(c)
        .bind(generation)
        .execute(tx.conn())
        .await?;
        tx.commit().await?;
        let delivery = authorize(&state, pool, &jobs[0]).await?.unwrap();
        let preview = &delivery.payload["preview"];
        assert_eq!(preview["text"], "@reader");
        assert!(!preview["team"].as_str().unwrap().is_empty());
        assert!(!preview["sender"].as_str().unwrap().is_empty());
        let mut tx = buzz_db::begin_web_push(pool, c).await?;
        sqlx::query("UPDATE web_push_devices SET focus_team=$3,focus_until=now()+interval '30 seconds' WHERE community_id=$1 AND generation=$2")
            .bind(c).bind(generation).bind(team).execute(tx.conn()).await?;
        tx.commit().await?;
        assert!(authorize(&state, pool, &jobs[0]).await?.is_none());
        let mut tx = buzz_db::begin_web_push(pool, c).await?;
        sqlx::query(
            "UPDATE web_push_devices SET focus_team=NULL WHERE community_id=$1 AND generation=$2",
        )
        .bind(c)
        .bind(generation)
        .execute(tx.conn())
        .await?;
        tx.commit().await?;
        buzz_db::event::soft_delete_event_and_update_thread(
            pool,
            community,
            &jobs[0].event_id,
            None,
            None,
        )
        .await?;
        assert!(authorize(&state, pool, &jobs[0]).await?.is_none());
        assert!(authorize(&state, pool, &jobs[1]).await?.is_some());
        state
            .db
            .remove_member(community, team, reader.as_bytes(), reader.as_bytes())
            .await?;
        assert!(authorize(&state, pool, &jobs[1]).await?.is_none());
        state
            .db
            .add_member(
                community,
                team,
                reader.as_bytes(),
                MemberRole::Member,
                Some(inviter.as_bytes()),
            )
            .await?;
        assert!(authorize(&state, pool, &jobs[1]).await?.is_none());
        // A fresh preference is active immediately, but cannot authorize a
        // message queued under the old membership (checked above).
        let mode: String = sqlx::query_scalar(
            "SELECT mode FROM web_push_teams WHERE community_id=$1 AND generation=$2 AND team=$3",
        )
        .bind(c)
        .bind(generation)
        .bind(team)
        .fetch_one(pool)
        .await?;
        assert_eq!(mode, "all");
        super::super::remove(pool, c, generation).await?;
        Ok(())
    }
}
