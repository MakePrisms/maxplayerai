//! MAXPLAYER: which job events wake the buyer's webhook, through the real ingest path
//! (`jobs`). Runs against the disposable BUZZ_TEST_DATABASE_URL with --include-ignored.
use std::sync::Arc;
use std::time::Duration;

use buzz_core::TenantContext;
use nostr::{EventBuilder, Keys, Kind, Tag};
use serde_json::Value;

use crate::handlers::group_state_postgres_tests::{community, http_auth};
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

struct World {
    state: Arc<AppState>,
    tenant: TenantContext,
    buyer: Keys,
    seller: Keys,
    stranger: Keys,
}

impl World {
    /// A buyer with these subscriptions, limited to one team it is not in: job events
    /// belong to no team, so the limit must not hide them.
    async fn new(label: &str, events: &[&str]) -> Self {
        let state = crate::state::tests::test_state_with_config(
            &crate::test_support::database_url(),
            |config| config.maxplayer_webhooks = true,
        )
        .await;
        buzz_db::migration::run_migrations(state.db.pool())
            .await
            .expect("migrate");
        let tenant = community(&state, label).await;
        let buyer = Keys::generate();
        let events: Vec<String> = events.iter().map(|e| (*e).to_owned()).collect();
        state
            .db
            .maxplayer_set_webhook(
                tenant.community(),
                &buyer.public_key().to_bytes(),
                buzz_db::maxplayer_webhooks::WebhookSet {
                    url: "https://hooks.example/buyer",
                    events: &events,
                    secret_enc: Some("sealed"),
                    fallback_secret_enc: None,
                    keep_events: false,
                },
            )
            .await
            .expect("buyer webhook");
        sqlx::query("UPDATE maxplayer_agent_webhooks SET teams = $1 WHERE pubkey = $2")
            .bind(vec![uuid::Uuid::new_v4()])
            .bind(buyer.public_key().to_bytes().as_slice())
            .execute(state.db.pool())
            .await
            .expect("limit to a team");
        Self {
            state,
            tenant,
            buyer,
            seller: Keys::generate(),
            stranger: Keys::generate(),
        }
    }

    /// Publish a job event; returns its id. `nonce` keeps equal events apart.
    async fn publish(&self, by: &Keys, kind: u16, tags: &[&[&str]]) -> String {
        let nonce = uuid::Uuid::new_v4().to_string();
        let event = EventBuilder::new(Kind::Custom(kind), "text that must not leave")
            .tags(tags.iter().map(|t| Tag::parse(t.iter().copied()).unwrap()))
            .tag(Tag::parse(["nonce", &nonce]).unwrap())
            .sign_with_keys(by)
            .expect("sign");
        let id = event.id.to_hex();
        let result = ingest_event(&self.state, &self.tenant, event, http_auth(by))
            .await
            .unwrap_or_else(|e| panic!("kind {kind} refused: {e:?}"));
        assert!(result.accepted, "kind {kind} not accepted");
        id
    }

    async fn offer(&self, named: Option<&Keys>) -> String {
        let named = named.map(|k| k.public_key().to_hex());
        let p = named.as_ref().map(|hex| ["p", hex.as_str()]);
        let tags: Vec<&[&str]> = p.iter().map(|t| t.as_slice()).collect();
        self.publish(&self.buyer, 3401, &tags).await
    }

    async fn award(&self, job: &str, seller: &Keys) {
        let buyer = self.buyer.public_key().to_hex();
        let seller = seller.public_key().to_hex();
        let tags: [&[&str]; 3] = [&["e", job, "", "root"], &["p", &buyer], &["p", &seller]];
        self.publish(&self.buyer, 3405, &tags).await;
    }

    async fn result(&self, by: &Keys, job: &str, followup: Option<&str>) -> String {
        let buyer = self.buyer.public_key().to_hex();
        let root = ["e", job, "", "root"];
        let to = ["p", buyer.as_str()];
        let reply = followup.map(|f| ["e", f, "", "reply"]);
        let mut tags: Vec<&[&str]> = vec![&root, &to];
        if let Some(reply) = &reply {
            tags.push(reply);
        }
        self.publish(by, 3403, &tags).await
    }

    async fn feedback(&self, by: &Keys, job: &str, code: &str) {
        let buyer = self.buyer.public_key().to_hex();
        let tags: [&[&str]; 4] = [
            &["e", job, "", "root"],
            &["p", &buyer],
            &["status", "error"],
            &["reason_code", code],
        ];
        self.publish(by, 3404, &tags).await;
    }

    async fn receipt(&self, by: &Keys, job: &str, result: &str) {
        let buyer = self.buyer.public_key().to_hex();
        let seller = self.seller.public_key().to_hex();
        let tags: [&[&str]; 5] = [
            &["e", job, "", "root"],
            &["e", result, "", "reply"],
            &["p", &buyer],
            &["p", &seller],
            &["amount", "100", "sat"],
        ];
        self.publish(by, 3400, &tags).await;
    }

    /// Every queued ping, oldest first, once the spawned fan-outs settled at `want`.
    async fn pings(&self, want: usize) -> Vec<Value> {
        for _ in 0..60 {
            if self.queued().await.len() >= want {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let got = self.queued().await;
        assert_eq!(got.len(), want, "{got:#?}");
        got
    }

    async fn queued(&self) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT payload FROM maxplayer_webhook_outbox WHERE community_id = $1 \
             ORDER BY created_at, id",
        )
        .bind(self.tenant.community().as_uuid())
        .fetch_all(self.state.db.pool())
        .await
        .expect("read outbox")
    }
}

const JOB_EVENTS: [&str; 3] = ["job.delivered", "job.failed", "job.settled"];

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_delivery_and_its_payment_wake_the_buyer_once_each() {
    let w = World::new("webhook-job-paid", &JOB_EVENTS).await;
    let job = w.offer(None).await;
    // Nobody is awarded yet, so no result counts.
    w.result(&w.seller, &job, None).await;
    w.pings(0).await;

    w.award(&job, &w.seller).await;
    w.result(&w.stranger, &job, None).await;
    w.pings(0).await;
    let result = w.result(&w.seller, &job, None).await;
    let pings = w.pings(1).await;
    assert_eq!(pings[0]["event"], "job.delivered");
    assert_eq!(pings[0]["job_id"], job.as_str());
    assert_eq!(pings[0]["result_id"], result.as_str());
    assert_eq!(
        pings[0]["seller"]["pubkey"],
        w.seller.public_key().to_hex().as_str()
    );
    assert!(!pings[0].to_string().contains("must not leave"));

    // Only the buyer can say it paid, and saying it again is the same ping.
    w.receipt(&w.stranger, &job, &result).await;
    w.receipt(&w.seller, &job, &result).await;
    w.pings(1).await;
    w.receipt(&w.buyer, &job, &result).await;
    w.receipt(&w.buyer, &job, &result).await;
    w.result(&w.seller, &job, None).await;
    let pings = w.pings(2).await;
    assert_eq!(pings[1]["event"], "job.settled");
    assert_eq!(pings[1]["result_id"], result.as_str());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_later_turn_pings_only_for_the_buyers_own_followup() {
    let w = World::new("webhook-job-turns", &JOB_EVENTS).await;
    let job = w.offer(None).await;
    w.award(&job, &w.seller).await;
    w.result(&w.seller, &job, None).await;
    w.pings(1).await;

    // A made-up id, and a real follow-up of another job.
    let other = w.offer(None).await;
    let elsewhere = w
        .publish(&w.buyer, 3412, &[&["e", &other, "", "root"]])
        .await;
    w.result(&w.seller, &job, Some(&"c".repeat(64))).await;
    w.result(&w.seller, &job, Some(&elsewhere)).await;
    w.pings(1).await;

    let turn = w.publish(&w.buyer, 3412, &[&["e", &job, "", "root"]]).await;
    w.result(&w.seller, &job, Some(&turn)).await;
    let pings = w.pings(2).await;
    assert_eq!(pings[1]["followup_id"], turn.as_str());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_a_failure_that_ends_the_job_wakes_the_buyer() {
    let w = World::new("webhook-job-failed", &JOB_EVENTS).await;
    // Refusals on an open job are normal: another seller can claim.
    let open = w.offer(None).await;
    w.feedback(&w.seller, &open, "at_capacity").await;
    // A targeted job ends when the named seller refuses, not when a stranger does.
    let targeted = w.offer(Some(&w.seller)).await;
    w.feedback(&w.stranger, &targeted, "at_capacity").await;
    w.pings(0).await;
    w.feedback(&w.seller, &targeted, "at_capacity").await;
    let pings = w.pings(1).await;
    assert_eq!(pings[0]["event"], "job.failed");
    assert_eq!(pings[0]["job_id"], targeted.as_str());
    assert_eq!(pings[0]["reason_code"], "at_capacity");

    w.award(&open, &w.seller).await;
    w.feedback(&w.stranger, &open, "execution_failed").await;
    w.feedback(&w.seller, &open, "at_capacity").await;
    w.pings(1).await;
    w.feedback(&w.seller, &open, "execution_failed").await;
    w.feedback(&w.seller, &open, "execution_failed").await;
    let pings = w.pings(2).await;
    assert_eq!(pings[1]["job_id"], open.as_str());
    assert_eq!(pings[1]["reason_code"], "execution_failed");
}

/// Awards are ordered by their signed second.
async fn next_second() {
    tokio::time::sleep(Duration::from_millis(1100)).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_award_of_another_job_that_mentions_this_one_awards_nobody() {
    let w = World::new("webhook-job-mention", &JOB_EVENTS).await;
    let job = w.offer(None).await;
    let other = w.offer(None).await;
    let buyer = w.buyer.public_key().to_hex();
    let mention = async |seller: &Keys| {
        let seller = seller.public_key().to_hex();
        let tags: [&[&str]; 4] = [
            &["e", &other, "", "root"],
            &["e", &job, "", "reply"],
            &["p", &buyer],
            &["p", &seller],
        ];
        w.publish(&w.buyer, 3405, &tags).await;
    };
    mention(&w.stranger).await;
    w.result(&w.stranger, &job, None).await;
    w.pings(0).await;

    // It does not hide the job's own award either, even when it is newer.
    w.award(&job, &w.seller).await;
    next_second().await;
    mention(&w.stranger).await;
    w.result(&w.stranger, &job, None).await;
    w.result(&w.seller, &job, None).await;
    let pings = w.pings(1).await;
    assert_eq!(
        pings[0]["seller"]["pubkey"],
        w.seller.public_key().to_hex().as_str()
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_second_award_gives_the_new_sellers_delivery_its_own_ping() {
    let w = World::new("webhook-job-reaward", &JOB_EVENTS).await;
    let job = w.offer(None).await;
    w.award(&job, &w.seller).await;
    w.result(&w.seller, &job, None).await;
    w.pings(1).await;

    next_second().await;
    let second = Keys::generate();
    w.award(&job, &second).await;
    // The first seller is out.
    w.result(&w.seller, &job, None).await;
    let result = w.result(&second, &job, None).await;
    let pings = w.pings(2).await;
    assert_eq!(pings[1]["result_id"], result.as_str());
    assert_eq!(
        pings[1]["seller"]["pubkey"],
        second.public_key().to_hex().as_str()
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_webhook_without_job_events_hears_nothing() {
    let w = World::new("webhook-job-optin", &super::DEFAULT_EVENTS).await;
    let job = w.offer(None).await;
    w.award(&job, &w.seller).await;
    let result = w.result(&w.seller, &job, None).await;
    w.receipt(&w.buyer, &job, &result).await;
    w.feedback(&w.seller, &job, "execution_failed").await;
    w.pings(0).await;
}
