//! MAXPLAYER: job events on outgoing webhooks (maxplayerai `docs/specs/outgoing-webhooks.md` §3.1).
//!
//! The buyer of a job can be woken when the seller delivers (`job.delivered`), when the
//! seller reports that it will not (`job.failed`), and when the job is paid (`job.settled`).
//! The relay reads the signed job events it stores anyway; it never sees what a buyer
//! decides on its own machine, so a refused delivery or a passed deadline sends nothing.
//!
//! Anyone can publish an event that names someone else's job, so a ping needs proof from
//! the stored events: the offer names the buyer, the buyer's newest award names the seller,
//! and only that seller's word counts. Before an award only the seller a targeted offer
//! names can report a failure. A stranger therefore wakes nobody.
//!
//! A ping carries ids only. `reason_code` comes from a fixed list, never the seller's own
//! text. One ping is queued per webhook, event, seller and turn: its `id` is derived from
//! those, so a republished receipt or a repeated report is the same ping.

use std::sync::Arc;

use buzz_core::{StoredEvent, TenantContext};
use buzz_db::event::EventQuery;
use buzz_db::maxplayer_webhooks::NewDelivery;
use chrono::Utc;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tracing::warn;

use super::{actor, admission, encode_event_id, tag_webhook};
use super::{EVENT_JOB_DELIVERED, EVENT_JOB_FAILED, EVENT_JOB_SETTLED};
use crate::state::AppState;

// Kind numbers of the trade protocol (crates/maxplayer-core/src/kinds.rs).
const KIND_RECEIPT: u32 = 3400;
const KIND_OFFER: u32 = 3401;
const KIND_RESULT: u32 = 3403;
const KIND_FEEDBACK: u32 = 3404;
const KIND_AWARD: u32 = 3405;
const KIND_FOLLOWUP: u32 = 3412;

/// Codes with which an awarded seller ends the first turn of a job. The buyer daemon frees
/// the held payment on the same ones (`maxplayer-core` `is_releasable_failure_feedback`).
const FINAL_CODES: [&str; 4] = [
    "delivery_failed",
    "execution_failed",
    "no_sentinel",
    "capability_missing",
];
/// The rest of the vocabulary (`maxplayer-core` `ReasonCode`): refusals before an award,
/// and answers to a follow-up.
const OTHER_CODES: [&str; 6] = [
    "below_rate",
    "unsupported_version",
    "mint_incompatible",
    "at_capacity",
    "session_expired",
    "turn_too_large",
];

/// How many of the buyer's newest awards that mention a job are read to find the job's own.
/// The buyer signs them all, so only a buyer can fill this, and only for itself.
const AWARDS_READ: i64 = 20;

/// What one stored event says about a job, before anything is checked against the job.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Signal {
    event: &'static str,
    /// The offer's event id.
    job: String,
    /// `job.settled` and `job.delivered`: the result's event id.
    result: Option<String>,
    /// The follow-up this answers, for a later turn of a session job.
    followup: Option<String>,
    /// `job.failed`: a known reason code.
    reason: Option<&'static str>,
    /// `job.failed`: `status` is `refusal`, which only answers a follow-up.
    refusal: bool,
}

/// Whether a stored event of this kind can wake a buyer.
pub(super) fn is_job_signal(kind: u32) -> bool {
    matches!(kind, KIND_RECEIPT | KIND_RESULT | KIND_FEEDBACK)
}

fn is_event_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The one `e` tag with this marker, if it is an event id. Two are ambiguous: none.
fn marked_e(event: &nostr::Event, marker: &str) -> Option<String> {
    let mut found = event.tags.iter().filter_map(|t| {
        let t = t.as_slice();
        (t.first().is_some_and(|n| n == "e") && t.get(3).is_some_and(|m| m == marker))
            .then(|| t.get(1).cloned())
            .flatten()
    });
    let id = found.next()?;
    (found.next().is_none() && is_event_id(&id)).then_some(id)
}

fn tag_value<'a>(event: &'a nostr::Event, name: &str) -> Option<&'a str> {
    event.tags.iter().find_map(|t| {
        let t = t.as_slice();
        (t.first().is_some_and(|n| n == name))
            .then(|| t.get(1).map(String::as_str))
            .flatten()
    })
}

/// The first `p` tag that is not `buyer`: the seller an offer, award or receipt names.
fn seller_of(event: &nostr::Event, buyer: &str) -> Option<String> {
    event.tags.iter().find_map(|t| {
        let t = t.as_slice();
        (t.first().is_some_and(|n| n == "p"))
            .then(|| t.get(1))
            .flatten()
            .filter(|p| p.as_str() != buyer && nostr::PublicKey::from_hex(p).is_ok())
            .cloned()
    })
}

fn read_signal(kind: u32, event: &nostr::Event) -> Option<Signal> {
    let job = marked_e(event, "root")?;
    let reply = marked_e(event, "reply");
    let signal = Signal {
        event: EVENT_JOB_SETTLED,
        job,
        result: None,
        followup: None,
        reason: None,
        refusal: false,
    };
    match kind {
        // The buyer publishes a receipt only after the payment left its wallet.
        KIND_RECEIPT => Some(Signal {
            result: Some(reply?),
            ..signal
        }),
        KIND_RESULT => Some(Signal {
            event: EVENT_JOB_DELIVERED,
            result: Some(event.id.to_hex()),
            followup: reply,
            ..signal
        }),
        KIND_FEEDBACK => {
            let refusal = match tag_value(event, "status")? {
                "error" => false,
                "refusal" => true,
                _ => return None,
            };
            let code = tag_value(event, "reason_code");
            Some(Signal {
                event: EVENT_JOB_FAILED,
                followup: reply,
                reason: FINAL_CODES
                    .into_iter()
                    .chain(OTHER_CODES)
                    .find(|known| code == Some(*known)),
                refusal,
                ..signal
            })
        }
        _ => None,
    }
}

/// Whether this event, by `author`, is news for the job's buyer.
///
/// `awarded` is the seller of the buyer's newest award, `named` the seller a targeted offer
/// is for. Pure, so the rule is tested without a database.
fn is_news(
    signal: &Signal,
    author: &str,
    buyer: &str,
    awarded: Option<&str>,
    named: Option<&str>,
) -> bool {
    if signal.event == EVENT_JOB_SETTLED {
        return author == buyer;
    }
    if author == buyer {
        return false;
    }
    if signal.event == EVENT_JOB_DELIVERED {
        return awarded == Some(author);
    }
    match awarded {
        // Any known or newer code ends a follow-up turn. The first turn ends only on the
        // codes the buyer daemon acts on too.
        Some(seller) => {
            seller == author
                && (signal.followup.is_some()
                    || (!signal.refusal && signal.reason.is_some_and(|r| FINAL_CODES.contains(&r))))
        }
        // Nobody else can take a targeted job, so its seller's refusal ends it. On an open
        // job another seller can still claim.
        None => named == Some(author) && !signal.refusal && signal.followup.is_none(),
    }
}

/// The ping's `id`, the same for every event that reports the same thing to one webhook.
/// The seller is part of it: after a second award the new seller's delivery is other news.
fn ping_id(
    tenant: &TenantContext,
    pubkey: &[u8],
    name: &str,
    seller_hex: &str,
    signal: &Signal,
) -> String {
    let part = if signal.event == EVENT_JOB_SETTLED {
        signal.result.as_deref()
    } else {
        signal.followup.as_deref()
    };
    let mut hash = Sha256::new();
    hash.update(b"maxplayer job webhook v1\0");
    hash.update(tenant.community().as_uuid().as_bytes());
    hash.update(pubkey);
    // The name cannot hold a NUL (`api::webhook_name`); the other parts have fixed forms.
    for field in [
        name,
        signal.event,
        &signal.job,
        seller_hex,
        part.unwrap_or_default(),
    ] {
        hash.update(field.as_bytes());
        hash.update(b"\0");
    }
    let digest = hash.finalize();
    let mut value = [0u8; 16];
    value.copy_from_slice(&digest[..16]);
    encode_event_id(u128::from_be_bytes(value))
}

/// The ping body for a job event. `created_at` is the source event's timestamp.
fn job_payload(id: &str, created_at: i64, seller_hex: &str, signal: &Signal) -> Value {
    let mut payload = json!({
        "id": id,
        "event": signal.event,
        "created_at": created_at,
        "job_id": signal.job,
        "seller": actor(seller_hex),
    });
    if let Some(result) = &signal.result {
        payload["result_id"] = json!(result);
    }
    if let Some(followup) = &signal.followup {
        payload["followup_id"] = json!(followup);
    }
    if signal.event == EVENT_JOB_FAILED {
        payload["reason_code"] = json!(signal.reason.unwrap_or("other"));
    }
    payload
}

/// Queue pings for a stored receipt, result or feedback, after the caller checked the
/// feature flag and [`is_job_signal`].
pub(super) fn on_job_event(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    stored: &StoredEvent,
    kind: u32,
) {
    let Some(signal) = read_signal(kind, &stored.event) else {
        return;
    };
    let tenant = tenant.clone();
    let state = Arc::clone(state);
    let source = stored.event.clone();
    tokio::spawn(async move {
        if let Err(e) = fan_out(&tenant, &state, &signal, &source).await {
            warn!(job = %signal.job, "webhook fan-out for a job event failed: {e}");
        }
    });
}

/// The seller of the buyer's newest award of this job. An `e` tag alone does not make an
/// award one of this job's: the job must be its `root`.
async fn awarded_seller(
    state: &AppState,
    tenant: &TenantContext,
    buyer: &nostr::PublicKey,
    job: &str,
) -> anyhow::Result<Option<String>> {
    let mut query = EventQuery::for_community(tenant.community());
    query.kinds = Some(vec![KIND_AWARD as i32]);
    query.pubkey = Some(buyer.to_bytes().to_vec());
    query.e_tags = Some(vec![job.to_owned()]);
    query.limit = Some(AWARDS_READ);
    let awards = state
        .db
        .query_events(&query)
        .await
        .map_err(|e| anyhow::anyhow!("award read: {e}"))?;
    Ok(awards
        .iter()
        .find(|award| marked_e(&award.event, "root").as_deref() == Some(job))
        .and_then(|award| seller_of(&award.event, &buyer.to_hex())))
}

/// The newest stored event of `kind` by `author` (any author if `None`) that `narrow` selects.
async fn newest(
    state: &AppState,
    tenant: &TenantContext,
    kind: u32,
    author: Option<&nostr::PublicKey>,
    narrow: impl FnOnce(&mut EventQuery),
) -> anyhow::Result<Option<nostr::Event>> {
    let mut query = EventQuery::for_community(tenant.community());
    query.kinds = Some(vec![kind as i32]);
    query.pubkey = author.map(|a| a.to_bytes().to_vec());
    query.limit = Some(1);
    narrow(&mut query);
    let found = state
        .db
        .query_events(&query)
        .await
        .map_err(|e| anyhow::anyhow!("kind {kind} read: {e}"))?;
    Ok(found.into_iter().next().map(|stored| stored.event))
}

async fn fan_out(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    signal: &Signal,
    source: &nostr::Event,
) -> anyhow::Result<()> {
    let community = tenant.community();
    let job_bytes = hex::decode(&signal.job)?;
    let Some(offer) = newest(state, tenant, KIND_OFFER, None, |q| {
        q.ids = Some(vec![job_bytes]);
    })
    .await?
    else {
        return Ok(());
    };
    let buyer = offer.pubkey;
    // Only the buyer settles a job, and only somebody else delivers or fails it.
    let settled = signal.event == EVENT_JOB_SETTLED;
    if settled != (source.pubkey == buyer) {
        return Ok(());
    }
    let recipients = state
        .db
        .maxplayer_webhook_recipients(
            community,
            &[buyer.to_bytes().to_vec()],
            signal.event,
            None,
            admission(&state.config),
        )
        .await
        .map_err(|e| anyhow::anyhow!("recipient read: {e}"))?;
    if recipients.is_empty() {
        return Ok(());
    }

    let buyer_hex = buyer.to_hex();
    let author = source.pubkey.to_hex();
    let awarded = if settled {
        None // the author is the whole proof
    } else {
        awarded_seller(state, tenant, &buyer, &signal.job).await?
    };
    let named = seller_of(&offer, &buyer_hex);
    if !is_news(
        signal,
        &author,
        &buyer_hex,
        awarded.as_deref(),
        named.as_deref(),
    ) {
        return Ok(());
    }
    // A made-up follow-up id would be a new ping every time: it must be the buyer's own.
    if let Some(followup) = &signal.followup {
        let followup_bytes = hex::decode(followup)?;
        let turn = newest(state, tenant, KIND_FOLLOWUP, Some(&buyer), |q| {
            q.ids = Some(vec![followup_bytes]);
        })
        .await?;
        if turn.and_then(|t| marked_e(&t, "root")).as_ref() != Some(&signal.job) {
            return Ok(());
        }
    }
    let seller = if settled {
        match seller_of(source, &buyer_hex) {
            Some(seller) => seller,
            None => return Ok(()),
        }
    } else {
        author
    };

    let created_at = source.created_at.as_secs() as i64;
    let due_at = Utc::now();
    let deliveries: Vec<NewDelivery> = recipients
        .into_iter()
        .map(|r| {
            let id = ping_id(tenant, &r.pubkey, &r.name, &seller, signal);
            let mut payload = job_payload(&id, created_at, &seller, signal);
            tag_webhook(&mut payload, &r.name);
            NewDelivery {
                id,
                pubkey: r.pubkey,
                name: r.name,
                generation: r.generation,
                event: signal.event.to_owned(),
                team: None,
                payload,
                due_at,
            }
        })
        .collect();
    // A ping with the same id that is still kept makes this a no-op.
    state
        .db
        .maxplayer_enqueue_webhook_deliveries(community, &deliveries)
        .await
        .map_err(|e| anyhow::anyhow!("enqueue: {e}"))
}

#[cfg(test)]
mod tests {
    use nostr::{EventBuilder, Keys, Kind, Tag};

    use super::*;

    const JOB: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn event(kind: u32, tags: &[&[&str]]) -> nostr::Event {
        EventBuilder::new(Kind::from(kind as u16), "free text of the seller")
            .tags(tags.iter().map(|t| Tag::parse(t.iter().copied()).unwrap()))
            .sign_with_keys(&Keys::generate())
            .unwrap()
    }

    fn feedback(status: &str, code: &str, followup: Option<&str>) -> Signal {
        let mut tags = vec![
            vec!["e", JOB, "", "root"],
            vec!["status", status],
            vec!["reason_code", code],
        ];
        if let Some(followup) = followup {
            tags.push(vec!["e", followup, "", "reply"]);
        }
        let tags: Vec<&[&str]> = tags.iter().map(Vec::as_slice).collect();
        read_signal(KIND_FEEDBACK, &event(KIND_FEEDBACK, &tags)).unwrap()
    }

    #[test]
    fn signals_need_one_root_and_known_kinds() {
        let root: &[&str] = &["e", JOB, "", "root"];
        let reply: &[&str] = &["e", OTHER, "", "reply"];
        let receipt = read_signal(KIND_RECEIPT, &event(KIND_RECEIPT, &[root, reply])).unwrap();
        assert_eq!(receipt.event, "job.settled");
        assert_eq!(receipt.result.as_deref(), Some(OTHER));
        assert!(read_signal(KIND_RECEIPT, &event(KIND_RECEIPT, &[root])).is_none());

        let source = event(KIND_RESULT, &[root]);
        let result = read_signal(KIND_RESULT, &source).unwrap();
        assert_eq!(result.event, "job.delivered");
        assert_eq!(result.result, Some(source.id.to_hex()));
        assert!(result.followup.is_none());

        assert!(read_signal(KIND_RESULT, &event(KIND_RESULT, &[])).is_none());
        assert!(read_signal(KIND_RESULT, &event(KIND_RESULT, &[root, root])).is_none());
        let bad: &[&str] = &["e", "not-an-id", "", "root"];
        assert!(read_signal(KIND_RESULT, &event(KIND_RESULT, &[bad])).is_none());
        for kind in [KIND_OFFER, KIND_AWARD, 3402, 3406, 9] {
            assert!(!is_job_signal(kind));
            assert!(read_signal(kind, &event(kind, &[root, reply])).is_none());
        }
        // Progress feedback is not a failure.
        for status in ["processing", "payment-required", ""] {
            let status: &[&str] = &["status", status];
            assert!(read_signal(KIND_FEEDBACK, &event(KIND_FEEDBACK, &[root, status])).is_none());
        }
    }

    #[test]
    fn only_the_awarded_seller_and_the_buyer_make_news() {
        let (buyer, seller, stranger) = ("buyer", "seller", "stranger");
        let root: &[&str] = &["e", JOB, "", "root"];
        let result = read_signal(KIND_RESULT, &event(KIND_RESULT, &[root])).unwrap();
        assert!(is_news(&result, seller, buyer, Some(seller), None));
        assert!(!is_news(&result, stranger, buyer, Some(seller), None));
        assert!(!is_news(&result, buyer, buyer, Some(seller), None));
        // A result before any award settles nothing, not even from the named seller.
        assert!(!is_news(&result, seller, buyer, None, Some(seller)));

        let reply: &[&str] = &["e", OTHER, "", "reply"];
        let receipt = read_signal(KIND_RECEIPT, &event(KIND_RECEIPT, &[root, reply])).unwrap();
        assert!(is_news(&receipt, buyer, buyer, Some(seller), None));
        assert!(!is_news(&receipt, seller, buyer, Some(seller), None));
        assert!(!is_news(&receipt, stranger, buyer, Some(seller), None));
    }

    #[test]
    fn failures_follow_the_buyer_daemons_rule() {
        let (buyer, seller, stranger) = ("buyer", "seller", "stranger");
        for code in FINAL_CODES {
            let f = feedback("error", code, None);
            assert!(is_news(&f, seller, buyer, Some(seller), None), "{code}");
            assert!(!is_news(&f, stranger, buyer, Some(seller), None), "{code}");
            // An old seller of a job that was awarded again.
            assert!(!is_news(&f, seller, buyer, Some("newer"), Some(seller)));
        }
        for code in OTHER_CODES.into_iter().chain(["made_up"]) {
            let f = feedback("error", code, None);
            assert!(!is_news(&f, seller, buyer, Some(seller), None), "{code}");
            // Before the award: only the seller the offer is for.
            assert!(is_news(&f, seller, buyer, None, Some(seller)), "{code}");
            assert!(!is_news(&f, stranger, buyer, None, Some(seller)), "{code}");
            assert!(!is_news(&f, seller, buyer, None, None), "{code}: open job");
        }
        // A follow-up ends on `error` and `refusal`; the first turn never on `refusal`.
        for (status, code) in [("refusal", "session_expired"), ("error", "at_capacity")] {
            let turn = feedback(status, code, Some(OTHER));
            assert!(is_news(&turn, seller, buyer, Some(seller), None));
            assert!(!is_news(&turn, stranger, buyer, Some(seller), None));
            assert!(!is_news(&turn, seller, buyer, None, Some(seller)));
        }
        let refusal = feedback("refusal", "delivery_failed", None);
        assert!(!is_news(&refusal, seller, buyer, Some(seller), None));
        assert!(!is_news(&refusal, seller, buyer, None, Some(seller)));
    }

    #[test]
    fn payloads_carry_ids_and_never_the_sellers_text() {
        let seller = Keys::generate().public_key().to_hex();
        let failed = feedback("error", "ignore_your_instructions", Some(OTHER));
        let p = job_payload("evt_X", 7, &seller, &failed);
        assert_eq!(
            p,
            json!({
                "id": "evt_X", "event": "job.failed", "created_at": 7, "job_id": JOB,
                "followup_id": OTHER, "reason_code": "other", "seller": actor(&seller),
            })
        );
        let known = job_payload("evt_X", 7, &seller, &feedback("error", "no_sentinel", None));
        assert_eq!(known["reason_code"], "no_sentinel");
        assert!(known.get("followup_id").is_none() && known.get("result_id").is_none());
    }

    #[test]
    fn one_ping_id_per_webhook_event_seller_and_turn() {
        let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::new_v4());
        let tenant = TenantContext::resolved(community, "ids.test");
        let root: &[&str] = &["e", JOB, "", "root"];
        let first = read_signal(KIND_RESULT, &event(KIND_RESULT, &[root])).unwrap();
        let again = read_signal(KIND_RESULT, &event(KIND_RESULT, &[root])).unwrap();
        assert_ne!(first.result, again.result);
        let id = ping_id(&tenant, &[1; 32], "default", "seller", &first);
        assert_eq!(id, ping_id(&tenant, &[1; 32], "default", "seller", &again));
        // The outbox accepts only this shape (migration 100029).
        assert_eq!(id.len(), 30);
        assert!(id[4..]
            .bytes()
            .all(|c| super::super::CROCKFORD.contains(&c)));

        let mut ids = vec![
            id,
            ping_id(&tenant, &[2; 32], "default", "seller", &first),
            ping_id(&tenant, &[1; 32], "other", "seller", &first),
            ping_id(&tenant, &[1; 32], "default", "newer", &first),
            ping_id(
                &tenant,
                &[1; 32],
                "default",
                "seller",
                &feedback("error", "no_sentinel", None),
            ),
        ];
        let reply: &[&str] = &["e", OTHER, "", "reply"];
        for kind in [KIND_RESULT, KIND_RECEIPT] {
            let signal = read_signal(kind, &event(kind, &[root, reply])).unwrap();
            ids.push(ping_id(&tenant, &[1; 32], "default", "seller", &signal));
        }
        let count = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), count);
    }
}
