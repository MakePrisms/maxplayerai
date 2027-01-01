//! Tell the seller (and the relay) that the delivery review refused a delivery for good.
//!
//! Without this a refused review lives only in the buyer's home: the seller sees a delivered job
//! that never settles, with no reason. The delivery watcher publishes one REJECT (kind 3407) per
//! refused result, carrying a fixed reason code and nothing else: no review text, no path, no log.
//!
//! Sent only for the two input refusals that describe the DELIVERY (`unsupported_input`,
//! `input_too_large`). Not sent for:
//! - a verdict refusal (`policy_refused`): the buyer's human may still accept that exact verdict;
//! - the other permanent input codes: they can be the buyer's or the reviewer's own fault;
//! - an availability error or a throttle: a later review can still pass;
//! - an inline answer: a REJECT names a commit, and an inline answer has none;
//! - a private review request over the message size limit: that measures the request (the task and
//!   the job's signed events), not the delivered files, so it is no fault of the delivery;
//! - a private job whose claim supports sessions: the relay closes the session's repo on a REJECT,
//!   and a later `collect` that passes would find a session it cannot continue.
//!
//! It moves no money and no job state. The reservation is released by the usual rules, and an
//! explicit `collect` still works: a later ACCEPT means the buyer changed its mind.
use super::{BuyerContext, RELAY_TIMEOUT, buyer_keys, now_unix, settlement};
use crate::checks::RejectReasonCode;
use crate::job_lifecycle;
use crate::review::state::Status;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Waits after a REJECT that did not land; the last one repeats. A relay that does not admit kind
/// 3407 refuses every try, so this must never become one write per sweep.
const RETRY_DELAYS_SECS: [i64; 4] = [120, 600, 3_600, 21_600];

/// Failed tries per result: how many, and when the next is due. In memory: a restart tries again.
#[derive(Debug, Default)]
pub(super) struct RejectRetries(BTreeMap<String, (usize, i64)>);

impl RejectRetries {
    fn due(&self, result_id: &str, now: i64) -> bool {
        self.0.get(result_id).is_none_or(|(_, next)| now >= *next)
    }
    fn failed(&mut self, result_id: &str, now: i64) {
        let entry = self.0.entry(result_id.to_owned()).or_default();
        entry.1 = now + RETRY_DELAYS_SECS[entry.0.min(RETRY_DELAYS_SECS.len() - 1)];
        entry.0 += 1;
    }
    fn never(&mut self, result_id: &str) {
        self.0.insert(result_id.to_owned(), (0, i64::MAX));
    }
}

/// The reason code for a hold this module reports, `None` for every other hold.
fn reason(status: &Status) -> Option<RejectReasonCode> {
    if status.state != "input_refused" {
        return None;
    }
    match crate::review::permanent_error_code(&status.detail)? {
        "unsupported_input" => Some(RejectReasonCode::ReviewUnsupportedInput),
        "input_too_large" => Some(RejectReasonCode::ReviewInputTooLarge),
        _ => None,
    }
}

enum Outcome {
    Sent,
    /// The hold changed while this read the relay, so there is nothing to report.
    HoldChanged,
    /// A private job that supports sessions: see the module docs.
    PrivateSession,
}

/// True when the relay would close a session's repo on a REJECT for this job. It decides that from
/// the awarded CLAIM's `session` tag. The RESULT cannot tell: a session's first `done` result is
/// byte-identical to a one-shot one. A public v2 job carries this evidence too, but its repo is not
/// a private job repo, so a REJECT closes nothing.
fn closes_a_session(evidence: &crate::private_content::evidence::PrivateEvidence) -> bool {
    !crate::private_content::public_v2::is_public(&evidence.offer)
        && crate::session::claim_supports_sessions(
            &crate::job_lifecycle::event_to_draft(&evidence.claim).tags,
        )
}

/// Present once the relay accepted the REJECT for this result, so a restart does not repeat it.
fn marker(context: &BuyerContext, result_id: &str) -> PathBuf {
    context.home.root.join("review-reject-sent").join(result_id)
}

/// Publish the REJECT for a refused turn-1 delivery if one is owed and due. Never fails the sweep.
pub(super) async fn report(context: &BuyerContext, status: &Status) {
    let Some(code) = reason(status) else { return };
    let Some(commit) = status.subject.commit.as_deref() else {
        return;
    };
    let (job_id, result_id) = (&status.subject.offer, &status.subject.event);
    let retries = || {
        context
            .reject_retries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    if marker(context, result_id).exists() || !retries().due(result_id, now_unix()) {
        return;
    }
    match send(context, status, commit, code).await {
        Ok(Outcome::Sent) => crate::opline!(
            "buyer: told the seller that the delivery review refused {job_id} ({})",
            code.as_str()
        ),
        Ok(Outcome::HoldChanged) => {}
        Ok(Outcome::PrivateSession) => retries().never(result_id),
        Err(error) => {
            retries().failed(result_id, now_unix());
            crate::opline!(
                "buyer: could not tell the seller that the delivery review refused {job_id}: {error}"
            );
        }
    }
}

async fn send(
    context: &BuyerContext,
    status: &Status,
    commit: &str,
    code: RejectReasonCode,
) -> Result<Outcome, String> {
    let home = &context.home;
    let (job_id, result_id) = (&status.subject.offer, &status.subject.event);
    let award = context
        .store
        .award_record(job_id)
        .map_err(|e| e.to_string())?
        .ok_or("no award for this job")?;
    let keys = buyer_keys(home)?;
    let view = job_lifecycle::fetch_job_view_async(
        home,
        &keys,
        job_id,
        RELAY_TIMEOUT,
        now_unix().max(0) as u64,
    )
    .await
    .map_err(|e| e.to_string())?;
    // The awarded seller's own result, at the commit the review looked at.
    let result = view
        .results
        .iter()
        .find(|r| {
            r.result_id == *result_id
                && r.seller_pubkey == award.seller_pubkey
                && r.commit_oid.as_deref() == Some(commit)
        })
        .ok_or("the refused result is not on the relay")?;
    if result
        .private_evidence
        .as_ref()
        .is_some_and(closes_a_session)
    {
        return Ok(Outcome::PrivateSession);
    }
    let mut draft =
        crate::gateway::reject_draft(job_id, result_id, &award.seller_pubkey, commit, code, "");
    if let Some(evidence) = &result.private_evidence {
        let policy = crate::private_content::runtime::Policy::for_evidence(home, evidence)
            .map_err(|e| e.to_string())?;
        draft = crate::private_content::carriers::project(
            &evidence.offer,
            &draft,
            Some(&evidence.award),
            None,
            &policy.host,
        )
        .map_err(|e| e.to_string())?;
    }
    let event = crate::gateway::nostr::event_builder(&draft)
        .map_err(|e| e.to_string())?
        .sign_with_keys(&keys)
        .map_err(|e| e.to_string())?;

    // Wait for the write session here, not under the lock below, which `collect` and every other
    // settle need: at boot the first write queues behind the relay sign-in. The publish keeps the
    // relay actor's own bound, because giving up earlier would abandon a write that can still land.
    if !context.relay.probe().await.map_err(|e| e.to_string())? {
        return Err("the relay does not answer".into());
    }

    // Serialize with `collect`: one that ran meanwhile may have passed the review and paid.
    let _guard = context.money_lock.lock().await;
    let seen = settlement::HoldSeen::of(status);
    let hold_now = settlement::auto_settle_review_hold(context, job_id);
    if !matches!(hold_now, Ok(Some(_))) || !settlement::hold_unchanged(hold_now, Some(&seen)) {
        return Ok(Outcome::HoldChanged);
    }
    context
        .relay
        .publish(event)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let path = marker(context, result_id);
    let saved = std::fs::create_dir_all(path.parent().unwrap_or(&home.root))
        .and_then(|()| std::fs::write(&path, b""));
    if let Err(error) = saved {
        // It did land. Back off instead of repeating it every sweep.
        return Err(format!("sent, but could not record that ({error})"));
    }
    Ok(Outcome::Sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(state: &str, detail: &str) -> Status {
        Status {
            subject: crate::review::Subject {
                offer: "a".repeat(64),
                event: "b".repeat(64),
                kind: crate::kinds::JOB_RESULT_KIND,
                commit: Some("c".repeat(40)),
            },
            state: state.into(),
            detail: detail.into(),
            retry: String::new(),
            updated_unix: 1,
        }
    }

    /// Only a refusal about the delivery itself is reported, by the strings this crate builds.
    #[test]
    fn only_final_delivery_input_refusals_have_a_reason() {
        let of = |code: &str| {
            let detail = crate::review::reviewer_error(code);
            reason(&status(
                crate::review::state::failure_state(&detail),
                &detail,
            ))
            .map(RejectReasonCode::as_str)
        };
        assert_eq!(of("unsupported_input"), Some("review_unsupported_input"));
        assert_eq!(of("input_too_large"), Some("review_input_too_large"));
        for code in [
            "input_integrity",
            "invalid_subject",
            "invalid_input",
            "invalid_request",
            "unauthorized_request",
            "rate_limited",
            "queue_full",
            "stale_request",
            "provider_timeout",
        ] {
            assert_eq!(of(code), None, "{code}");
        }
        let quoted = crate::review::reviewer_error("unsupported_input");
        for state in ["policy_refused", "error", "pending"] {
            assert_eq!(reason(&status(state, &quoted)), None, "{state}");
        }
    }

    /// Only a private job whose CLAIM supports sessions is skipped. The result is left untouched
    /// here: on turn 1 it looks the same with and without a session.
    #[test]
    fn only_a_private_session_claim_closes_a_session() {
        use crate::private_content::{evidence, public_v2};
        use nostr_sdk::prelude::{EventBuilder, Keys, Tag};
        let with_session = |mut e: evidence::PrivateEvidence| {
            let mut tags = e.claim.tags.to_vec();
            tags.push(Tag::parse(["session", "1"]).unwrap());
            e.claim = EventBuilder::new(e.claim.kind, "")
                .tags(tags)
                .sign_with_keys(&Keys::generate())
                .unwrap();
            e
        };
        let private = evidence::inline_fixture().0;
        assert!(!closes_a_session(&private), "one-shot private");
        assert!(closes_a_session(&with_session(private)), "private session");
        let public = public_v2::tests::git_fixture("text/plain", "text/plain").0;
        assert!(!closes_a_session(&public), "one-shot public");
        assert!(!closes_a_session(&with_session(public)), "public session");
    }

    #[test]
    fn failed_tries_back_off_and_keep_the_last_delay() {
        let mut retries = RejectRetries::default();
        assert!(retries.due("r", 0));
        let mut now = 0;
        for delay in RETRY_DELAYS_SECS.iter().chain([&21_600, &21_600]) {
            retries.failed("r", now);
            assert!(!retries.due("r", now + delay - 1), "{delay}");
            now += delay;
            assert!(retries.due("r", now), "{delay}");
        }
        assert!(retries.due("another", 0));
    }

    /// The delivery watcher itself: one REJECT per refused git result, none for a verdict refusal
    /// or while a failed try backs off, and no money moved.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_watcher_publishes_one_reject_for_a_refused_git_delivery() {
        use crate::gateway::{self, ClaimPayment, OfferDraft, PaymentMode};
        use nostr_sdk::prelude::{Client, Filter, Keys, Kind};
        use std::time::Duration;
        let relay = crate::test_relay::start_default().await;
        let relay_url = relay.url().await.to_string();
        let root = tempfile::tempdir().expect("tempdir");
        let mut home = crate::home::bootstrap(root.path()).expect("bootstrap home");
        home.config.relay_url = relay_url.clone();
        home.config.review.buyer_delivery = true;
        home.config
            .review
            .reviewers
            .insert(relay_url.clone(), Keys::generate().public_key().to_hex());
        let (_lock, context, _socket) = super::super::bootstrap(home).await.expect("buyer");
        let net = Client::new(Keys::generate());
        net.add_relay(&relay_url).await.expect("add relay");
        net.connect().await;
        net.wait_for_connection(Duration::from_secs(5)).await;
        let publish = |keys: &Keys, draft: &gateway::EventDraft| {
            let event = gateway::nostr::event_builder(draft)
                .expect("event builder")
                .sign_with_keys(keys)
                .expect("sign");
            let net = net.clone();
            async move {
                net.send_event(&event).await.expect("publish");
                event.id.to_hex()
            }
        };
        let buyer = buyer_keys(&context.home).expect("buyer keys");
        let (buyer_hex, seller) = (buyer.public_key().to_hex(), Keys::generate());
        let seller_hex = seller.public_key().to_hex();
        let (task, output, commit) = ("make a page", "text/html", "c".repeat(40));
        let offer = OfferDraft::new(task, output, 0, now_unix() as u64 + 3_600, &seller_hex)
            .with_payment_mode(PaymentMode::None)
            .to_event_draft();
        let job_id = publish(&buyer, &offer).await;
        let claim = gateway::claim_draft(
            &job_id,
            &buyer_hex,
            &seller_hex,
            ClaimPayment::None,
            &[],
            &Default::default(),
        );
        let claim_id = publish(&seller, &claim).await;
        let award = gateway::award_draft(&job_id, &claim_id, &buyer_hex, &seller_hex);
        let award_id = publish(&buyer, &award).await;
        let result = gateway::git_result_draft(
            &job_id,
            &buyer_hex,
            output,
            "https://example.invalid/repo.git",
            "main",
            &commit,
            0,
            &job_lifecycle::job_hash_for_offer(&job_id, task, 0),
            &"ab".repeat(32),
            "",
            &[],
        );
        let result_id = publish(&seller, &result).await;
        let now = now_unix();
        context.store.reserve(&job_id, 0, 0, now).expect("reserve");
        context
            .store
            .record_award(&job_id, &claim_id, &award_id, &seller_hex, 0, now)
            .expect("record award");
        let hold = |state: &str, detail: &str| {
            let subject = crate::review::Subject {
                offer: job_id.clone(),
                event: result_id.clone(),
                kind: crate::kinds::JOB_RESULT_KIND,
                commit: Some(commit.clone()),
            };
            crate::review::state::write(&context.home.root, &subject, state, detail)
                .expect("write hold");
        };
        let rejects = || async {
            net.fetch_events(
                Filter::new().kind(Kind::Custom(crate::kinds::JOB_REJECT_KIND)),
                Duration::from_secs(2),
            )
            .await
            .expect("rejects")
            .into_iter()
            .collect::<Vec<_>>()
        };

        hold("policy_refused", "review: execution-safety verdict refused");
        super::super::settle_awarded(&context, None).await;
        assert!(rejects().await.is_empty(), "a human may accept a verdict");

        // The real detail text for a file the review cannot read: it names the file.
        let detail = crate::review::FileIssue {
            path: "private/customer-name.woff2".into(),
            side: crate::review::FileSide::New,
            reason: crate::review::FileReason::FontInvalid,
        }
        .detail();
        hold("input_refused", &detail);
        context
            .reject_retries
            .lock()
            .unwrap()
            .failed(&result_id, now_unix());
        super::super::settle_awarded(&context, None).await;
        assert!(rejects().await.is_empty(), "a failed try backs off");

        context.reject_retries.lock().unwrap().0.clear();
        super::super::settle_awarded(&context, None).await;
        let seen = rejects().await;
        assert_eq!(seen.len(), 1, "{seen:?}");
        let event = &seen[0];
        assert_eq!(event.pubkey, buyer.public_key());
        assert_eq!(event.content, "");
        let json = serde_json::to_string(event).expect("json");
        assert!(!json.contains("customer-name"), "{json}");
        let has = |row: &[&str]| event.tags.iter().any(|tag| tag.as_slice() == row);
        assert!(has(&["reason_code", "review_unsupported_input"]), "{json}");
        assert!(has(&["e", &job_id, "", "root"]), "{json}");
        assert!(has(&["e", &result_id, "", "reply"]), "{json}");
        assert!(has(&["p", &seller_hex]), "{json}");
        assert!(has(&["commit", &commit]), "{json}");

        // The next sweep, and one after a restart (no in-memory state), send nothing more.
        context.reject_retries.lock().unwrap().0.clear();
        super::super::settle_awarded(&context, None).await;
        assert_eq!(rejects().await.len(), 1);
        assert_eq!(
            context.store.awarded_unsettled_job_ids().expect("jobs"),
            vec![job_id.clone()],
            "the reservation is untouched"
        );
        net.disconnect().await;
        relay.shutdown();
    }
}
