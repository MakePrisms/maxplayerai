//! The delivery watcher settling session turns ≥ 2 (docs/specs/session-jobs.md §8.4).
//!
//! Two kinds of test. The end-to-end ones drive `settle_awarded`, the watcher's own pass, against a
//! real in-process relay and the sealed `collect_turn_async` (a free inline turn that settles, and a
//! priced turn whose forged payment request is refused before anything is spent). The others swap
//! the pay step for [`FakePay`] so the watcher's own guards (turn order, the money lock, the review
//! hold) can be driven without a mint; everything around the pay step is the production code.
use super::reservations::{Released, ReservationState};
use super::*;
use crate::home::bootstrap as bootstrap_home;
use nostr_relay_builder::prelude::{LocalRelay, RelayBuilder};
use nostr_sdk::prelude::{Client, Keys};
use session_reply::{TurnPay, TurnPayFuture};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use store::BuyerTurn;

struct Daemon {
    context: Arc<BuyerContext>,
    net: Client,
    _lock: HomeLock,
    _root: tempfile::TempDir,
    _relay: LocalRelay,
}

impl Daemon {
    async fn start(buyer_review: bool) -> Self {
        let relay = LocalRelay::new(RelayBuilder::default());
        relay.run().await.expect("relay run");
        let relay_url = relay.url().await.to_string();
        let root = tempfile::tempdir().expect("tempdir");
        let mut home = bootstrap_home(root.path()).expect("bootstrap home");
        home.config.relay_url = relay_url.clone();
        home.config.review.buyer_delivery = buyer_review;
        let (lock, context, _socket) = bootstrap(home).await.expect("buyer bootstrap");
        // Counterparty events come from a client that is NOT the daemon's (one nostr-sdk client
        // does not observe what it published itself).
        let net = Client::new(Keys::generate());
        net.add_relay(&relay_url).await.expect("add relay");
        net.connect().await;
        net.wait_for_connection(Duration::from_secs(5)).await;
        Self {
            context,
            net,
            _lock: lock,
            _root: root,
            _relay: relay,
        }
    }

    fn buyer(&self) -> Keys {
        buyer_keys(&self.context.home).expect("buyer keys")
    }

    async fn publish(&self, keys: &Keys, draft: &crate::gateway::EventDraft) -> nostr_sdk::Event {
        let event = crate::gateway::nostr::event_builder(draft)
            .expect("event builder")
            .sign_with_keys(keys)
            .expect("sign");
        self.net.send_event(&event).await.expect("publish");
        event
    }
}

fn hex(n: u64) -> String {
    format!("{n:064x}")
}
// Keep the job id's distinguishing TAIL (test jobs differ only in their last digits).
fn followup_of(job: &str, turn: u32) -> String {
    format!("f{turn:03x}{}", &job[4..])
}
fn result_of(job: &str, turn: u32) -> String {
    format!("e{turn:03x}{}", &job[4..])
}

/// Turn 1's accept-bind, as `collect` leaves it: an inline delivery of `answer`.
#[allow(clippy::too_many_arguments)]
fn write_turn_one_bind(
    home: &MaxplayerHome,
    job_id: &str,
    claim_id: &str,
    result_id: &str,
    seller: &str,
    payment_mode: crate::gateway::PaymentMode,
    amount_sats: u64,
    job_hash: &str,
) {
    let answer = "turn one answer";
    let bind = job_lifecycle::AcceptedBind {
        private_evidence: None,
        job_id: job_id.into(),
        claim_id: claim_id.into(),
        result_id: result_id.into(),
        seller_pubkey: seller.into(),
        commit_oid: crate::receipt::result_content_hash_hex(answer),
        repo: String::new(),
        branch: String::new(),
        delivery_kind: Some(crate::receipt::DeliveryKind::Inline.as_str().into()),
        inline_answer: Some(answer.into()),
        job_hash: job_hash.into(),
        amount_sats,
        accept_event_id: hex(0xacce),
        accepted_at: 1,
        seller_signature: "ab".repeat(32),
        creq_hash: None,
        accepted_mints: Vec::new(),
        funding_mint: None,
        delivery_mint: None,
        agent_used: None,
        model_used: None,
        contribution: None,
        payment_mode,
        followup_id: None,
    };
    let dir = home.root.join("jobs");
    std::fs::create_dir_all(&dir).expect("jobs dir");
    std::fs::write(
        dir.join(format!("{job_id}.json")),
        serde_json::to_string_pretty(&bind).expect("bind json"),
    )
    .expect("write bind");
}

/// A session job on the relay with turn 1 settled and turn 2 sent: offer, session-capable claim,
/// award, turn-1 result + bind, and the buyer's signed follow-up stored as `sent`.
struct Session {
    job_id: String,
    followup_id: String,
    seller: Keys,
    output: &'static str,
    job_hash: String,
    amount: u64,
}

async fn session_on_relay(daemon: &Daemon, amount: u64) -> Session {
    session_on_relay_due(daemon, amount, None).await
}

/// [`session_on_relay`] with turn 2 due at `turn_deadline` (default: the offer's deadline).
async fn session_on_relay_due(daemon: &Daemon, amount: u64, turn_deadline: Option<u64>) -> Session {
    use crate::gateway::{self, ClaimPayment, OfferDraft, PaymentMode, TagSpec};
    let context = &daemon.context;
    let buyer = daemon.buyer();
    let buyer_hex = buyer.public_key().to_hex();
    let seller = Keys::generate();
    let seller_hex = seller.public_key().to_hex();
    let (task, output) = ("keep talking", "text/plain");
    let deadline = now_unix() as u64 + 3_600;
    let free = amount == 0;
    let mode = if free {
        PaymentMode::None
    } else {
        PaymentMode::Sat
    };

    let offer = OfferDraft::new(task, output, amount, deadline, &seller_hex)
        .with_payment_mode(mode)
        .accepting_delivery(["inline"])
        .to_event_draft();
    let job_id = daemon.publish(&buyer, &offer).await.id.to_hex();
    let creq;
    let payment = if free {
        ClaimPayment::None
    } else {
        creq = gateway::creq::build_seller_creq(
            &job_id,
            amount,
            "sat",
            &[crate::home::DEFAULT_MINT_URL.to_string()],
            &seller_hex,
        )
        .expect("creq");
        ClaimPayment::Sat(&creq)
    };
    let mut claim = gateway::claim_draft(
        &job_id,
        &buyer_hex,
        &seller_hex,
        payment,
        &[],
        &Default::default(),
    );
    claim.tags.push(TagSpec::new(["session", "1"]));
    let claim_id = daemon.publish(&seller, &claim).await.id.to_hex();
    let award = gateway::award_draft(&job_id, &claim_id, &buyer_hex, &seller_hex);
    let award_id = daemon.publish(&buyer, &award).await.id.to_hex();

    let job_hash = job_lifecycle::job_hash_for_offer(&job_id, task, amount);
    let turn_one = gateway::inline_result_draft(
        &job_id,
        &buyer_hex,
        output,
        amount,
        &job_hash,
        &"ab".repeat(32),
        "turn one answer",
        &[],
    );
    let turn_one_id = daemon.publish(&seller, &turn_one).await.id.to_hex();

    // Turn 1 is settled, exactly as the job pass leaves it: award row, spent reservation, bind.
    let now = now_unix();
    context
        .store
        .record_award(&job_id, &claim_id, &award_id, &seller_hex, amount, now)
        .expect("record award");
    context
        .store
        .convert_to_spent(&job_id, amount, now)
        .expect("turn 1 spent");
    write_turn_one_bind(
        &context.home,
        &job_id,
        &claim_id,
        &turn_one_id,
        &seller_hex,
        mode,
        amount,
        &job_hash,
    );
    context
        .store
        .open_session(&job_id, amount * 10, now)
        .expect("session");

    // Turn 2: the buyer's signed follow-up, reserved (priced) and sent.
    let followup = crate::session::followup_draft(&crate::session::FollowUp {
        offer_id: job_id.clone(),
        seller_pubkey: seller_hex.clone(),
        status: crate::session::FollowUpStatus::Turn,
        prev_result_id: Some(turn_one_id),
        turn: Some(2),
        deadline_unix: Some(turn_deadline.unwrap_or(deadline)),
        text: Some("and another thing".into()),
    })
    .expect("follow-up draft");
    let followup = daemon.publish(&buyer, &followup).await;
    let followup_id = followup.id.to_hex();
    {
        use nostr_sdk::JsonUtil;
        context
            .store
            .put_turn(
                &followup_id,
                &job_id,
                2,
                &followup.as_json(),
                amount,
                turn_deadline.unwrap_or(deadline),
                now,
            )
            .expect("put turn");
    }
    if !free {
        context
            .store
            .reserve(&followup_id, amount, 1_000_000, now)
            .expect("reserve turn 2");
    }
    context
        .store
        .set_turn_state(&followup_id, "sent", None, now)
        .expect("sent");
    Session {
        job_id,
        followup_id,
        seller,
        output,
        job_hash,
        amount,
    }
}

/// The seller's turn-2 result: an inline answer replying to the follow-up, with `creq` if given.
async fn deliver_turn_two(
    daemon: &Daemon,
    session: &Session,
    answer: &str,
    creq: Option<&str>,
) -> nostr_sdk::Event {
    let buyer_hex = daemon.buyer().public_key().to_hex();
    let mut draft = crate::gateway::inline_result_draft(
        &session.job_id,
        &buyer_hex,
        session.output,
        session.amount,
        &session.job_hash,
        &"ab".repeat(32),
        answer,
        &[],
    );
    crate::session::append_result_tags(
        &mut draft,
        Some(&session.followup_id),
        crate::session::TurnStatus::Done,
        false,
        creq,
    );
    daemon.publish(&session.seller, &draft).await
}

// A priced turn 2 whose deadline passed with no result: the FIRST get_job after the deadline
// releases it, and its `settlement` and `session` both say so. The release used to run only inside
// the `session` view, after `settlement` was built, so that read returned `turn_status: no_response`
// beside a note saying turn 2 was still in flight (`awaiting_delivery`). Red-on-revert: drop the
// `sweep_overdue_turns` call in get_job and the first read's settlement says `awaiting_delivery`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_get_job_after_a_turn_deadline_reports_the_release_in_settlement_and_session() {
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let due = now_unix() as u64 - 5;
    let session = session_on_relay_due(&daemon, 10, Some(due)).await;
    let followup = session.followup_id.as_str();
    assert_eq!(
        context.store.turn(followup).unwrap().unwrap().state,
        "sent",
        "harness check: nothing released turn 2 before the read"
    );

    let read = get_job(context, json!(1), json!({ "job_id": session.job_id }))
        .await
        .result
        .expect("get_job returns a view");
    let (settlement, view) = (&read["settlement"], &read["session"]);
    assert_eq!(view["turn_status"], "no_response", "{view}");
    assert_eq!(view["status"], "no_response", "{view}");
    assert_eq!(settlement["turn"], 2, "{settlement}");
    assert_eq!(settlement["state"], "none", "{settlement}");
    let note = settlement["note"].as_str().unwrap_or_default();
    assert!(note.contains("no_response") && !note.contains("in flight"), "{note}");
    assert_eq!(context.store.turn(followup).unwrap().unwrap().state, "no_response");
    assert_eq!(
        context.store.reservation(followup).unwrap().map(|(state, _)| state),
        Some(reservations::ReservationState::Released),
        "the turn's reservation is released"
    );
}

// A relay-seen delivery is recorded only on a turn that is still `sent`: facts read outside the money
// lock must never set a settled, refused or released turn back to `delivered` (that turned a paid
// turn into `collect_required` and status back into `turn_sent`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_seen_delivery_never_reopens_a_settled_refused_or_released_turn() {
    let daemon = Daemon::start(false).await;
    let store = &daemon.context.store;
    let now = now_unix();
    for (n, state) in [(2u32, "collected"), (3, "refused"), (4, "no_response")] {
        let followup = hex(0xf000 + u64::from(n));
        store.put_turn(&followup, &hex(0xb0b), n, "{}", 10, now as u64 + 600, now).unwrap();
        store.set_turn_state(&followup, state, None, now).unwrap();
        assert!(!store.mark_turn_delivered(&followup, &hex(0xe1), now).unwrap(), "{state}");
        assert_eq!(store.turn(&followup).unwrap().unwrap().state, state);
    }
    // Not yet sent, or already delivered (with its own result): left alone too.
    let pending = hex(0xf006);
    store.put_turn(&pending, &hex(0xb0b), 6, "{}", 10, now as u64 + 600, now).unwrap();
    assert!(!store.mark_turn_delivered(&pending, &hex(0xe1), now).unwrap());
    assert_eq!(store.turn(&pending).unwrap().unwrap().state, "pending");
    let sent = hex(0xf005);
    store.put_turn(&sent, &hex(0xb0b), 5, "{}", 10, now as u64 + 600, now).unwrap();
    store.set_turn_state(&sent, "sent", None, now).unwrap();
    assert!(store.mark_turn_delivered(&sent, &hex(0xe1), now).unwrap());
    let row = store.turn(&sent).unwrap().unwrap();
    assert_eq!((row.state.as_str(), row.result_id.as_deref()), ("delivered", Some(hex(0xe1).as_str())));
    assert!(!store.mark_turn_delivered(&sent, &hex(0xe2), now).unwrap());
    assert_eq!(store.turn(&sent).unwrap().unwrap().result_id, Some(hex(0xe1)));
    // The no_response mark is guarded the same way: only a pending or sent turn.
    assert_eq!(store.mark_turn_no_response_and_release(&sent, now).unwrap(), None, "delivered stays delivered");
    assert_eq!(
        store.mark_turn_no_response_and_release(&pending, now).unwrap(),
        Some(Released::NoReservation)
    );
}

// #1480 review r4 L3: marking a turn `no_response` and freeing its reservation is one write, and a
// turn already moved on frees nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_marked_no_response_frees_its_reservation_in_the_same_write() {
    let daemon = Daemon::start(false).await;
    let store = &daemon.context.store;
    let now = now_unix();
    let turn = hex(0xf101);
    store.put_turn(&turn, &hex(0xb0b), 2, "{}", 10, now as u64 + 600, now).unwrap();
    store.set_turn_state(&turn, "sent", None, now).unwrap();
    store.reserve(&turn, 10, 1_000, now).unwrap();
    assert_eq!(
        store.mark_turn_no_response_and_release(&turn, now).unwrap(),
        Some(Released::Freed { amount: 10 })
    );
    assert_eq!(store.turn(&turn).unwrap().unwrap().state, "no_response");
    assert_eq!(store.reservation(&turn).unwrap().map(|r| r.0), Some(ReservationState::Released));
    assert_eq!(store.mark_turn_no_response_and_release(&turn, now).unwrap(), None, "once");
    // #1480 review r5 L1: a turn already paid for (its collect stopped before marking it
    // collected) is left exactly as it was: still live, so it is not sent and paid again.
    // Red-on-revert: commit on `WasSpent` and `paid` reads `no_response`.
    let paid = hex(0xf102);
    store.put_turn(&paid, &hex(0xb0b), 3, "{}", 10, now as u64 + 600, now).unwrap();
    store.set_turn_state(&paid, "sent", None, now).unwrap();
    store.reserve(&paid, 10, 1_000, now).unwrap();
    store.convert_to_spent(&paid, 10, now).unwrap();
    assert_eq!(
        store.mark_turn_no_response_and_release(&paid, now).unwrap(),
        Some(Released::WasSpent)
    );
    assert_eq!(store.turn(&paid).unwrap().unwrap().state, "sent");
    assert_eq!(store.reservation(&paid).unwrap().map(|r| r.0), Some(ReservationState::Spent));
}

// The `session` view itself never releases a turn: only get_job's single sweep before `settlement`
// does. A second sweep inside the view could split the two fields within one response, or release
// a delivered turn whose inline answer the delivery review withheld from the view. Red-on-revert:
// put the sweep back in `session_reply::view` and the turn reads `no_response` after the first call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_session_view_never_releases_a_turn_itself() {
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let due = now_unix() as u64 - 5;
    let session = session_on_relay_due(&daemon, 10, Some(due)).await;
    let keys = buyer_keys(&context.home).expect("buyer keys");
    let view = job_lifecycle::fetch_job_view_async(
        &context.home,
        &keys,
        &session.job_id,
        RELAY_TIMEOUT,
        now_unix() as u64,
    )
    .await
    .expect("job view");
    let _ = session_reply::view(context, &view, false);
    assert_eq!(
        context.store.turn(&session.followup_id).unwrap().unwrap().state,
        "sent",
        "the view reads, it does not release"
    );
    // #1480 review r3 H1: a stalled read (unconfirmed, no offer, no results) certifies nothing,
    // even when it began past the deadline. Red-on-revert: drop the `read_confirmed` guard in
    // `sweep_overdue_turns` and the turn reads `no_response` here.
    let stalled = job_lifecycle::JobView {
        read_confirmed: false,
        offer: None,
        results: Vec::new(),
        ..view.clone()
    };
    session_reply::sweep_overdue_turns(context, &stalled, now_unix()).await;
    let still_sent = |why: &str| {
        assert_eq!(context.store.turn(&session.followup_id).unwrap().unwrap().state, "sent", "{why}");
    };
    still_sent("a stalled read releases nothing");
    let unconfirmed_offer = job_lifecycle::JobView { read_confirmed: false, ..view.clone() };
    session_reply::sweep_overdue_turns(context, &unconfirmed_offer, now_unix()).await;
    still_sent("an unconfirmed read releases nothing");
    // #1480 review r4 L2: a confirmed read that found no offer read its results the legacy way.
    // Red-on-revert: drop `|| view.offer.is_none()` and the turn reads `no_response` here.
    let offerless = job_lifecycle::JobView {
        read_confirmed: true,
        offer: None,
        results: Vec::new(),
        ..view.clone()
    };
    session_reply::sweep_overdue_turns(context, &offerless, now_unix()).await;
    still_sent("a confirmed read without the offer releases nothing");
    session_reply::sweep_overdue_turns(context, &view, now_unix()).await;
    assert_eq!(
        context.store.turn(&session.followup_id).unwrap().unwrap().state,
        "no_response"
    );
}

// swarm_job_status, end to end through `job_status`: three running one-off tasks whose task rows
// still say `posted` read `settled` (paid: award + spent reservation), `settled` (free: award +
// the real free-collect record file) and `released` (released reservation), with no stage_secs.
// Red-on-revert: pass `Ledger::Open` at the `job_status` call site and the paid and free tasks
// read `awarded`, the released one `awaiting_claim`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swarm_status_reads_paid_free_and_released_tasks_off_the_ledger() {
    use super::store::swarm::{NewTask, SwarmJobRow};
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let store = &context.store;
    let now = now_unix();
    let job = SwarmJobRow {
        d: "status-1".into(),
        swarm: "math".into(),
        title: "t".into(),
        goal: "g".into(),
        starts: now as u64 - 60,
        ends: now as u64 + 3_600,
        budget_sats: 10_000,
        status: "in_progress".into(),
        result: None,
        steering: Vec::new(),
        idle_reason: None,
        members_json: "[]".into(),
        published_status: None,
        published_update: None,
        last_update_unix: 0,
    };
    store.insert_swarm_job(&job, now).expect("swarm job");
    let posted = |n: u64| {
        let t = NewTask { text: format!("task {n}"), duration_secs: 600, max_sats: 10, ..NewTask::default() };
        let id = store.queue_swarm_task("status-1", &t, "agent", now).expect("queue");
        let seller = "5".repeat(64);
        assert!(store.claim_swarm_task(id, &seller, 10, now as u64 + 600, now as u64, None, None, None).unwrap());
        let job_id = hex(0x5000 + n);
        store.set_swarm_task_job(id, &job_id, now as u64).unwrap();
        (id, job_id, seller)
    };
    let (paid, paid_job, seller) = posted(1);
    store.reserve(&paid_job, 10, 1_000_000, now).unwrap();
    store.record_award(&paid_job, &hex(0xc1), &hex(0xa1), &seller, 10, now).unwrap();
    store.convert_to_spent(&paid_job, 10, now).unwrap();
    let (free, free_job, seller) = posted(2);
    store.record_award(&free_job, &hex(0xc2), &hex(0xa2), &seller, 0, now).unwrap();
    let record = collect::free_collect_record_path(&context.home, &free_job);
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(&record, "{}").unwrap();
    let (gone, gone_job, _) = posted(3);
    store.reserve(&gone_job, 10, 1_000_000, now).unwrap();
    store.release(&gone_job, now).unwrap();
    let (open, _, _) = posted(4);

    let status = super::swarm::job_status(context, "me", "status-1", 0).expect("status");
    let stage = |id: i64| {
        let row = status["running"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("task {id} in running: {status}"))
            .clone();
        (row["stage"].as_str().unwrap_or_default().to_owned(), row["stage_secs"].clone())
    };
    assert_eq!(stage(paid), ("settled".into(), Value::Null), "{status}");
    assert_eq!(stage(free), ("settled".into(), Value::Null), "{status}");
    assert_eq!(stage(gone), ("released".into(), Value::Null), "{status}");
    assert_eq!(stage(open).0, "awaiting_claim", "nothing in the ledger yet: {status}");
}

async fn settlement_of(context: &BuyerContext, job_id: &str) -> Value {
    let read = get_job(context, json!(1), json!({ "job_id": job_id }))
        .await
        .result
        .expect("get_job returns a view");
    read["settlement"].clone()
}

// ★ Turn 2 of a FREE session settles with no collect call: the watcher's own pass, woken by the
// turn's result event, accepts it, verifies it, writes the free record and materializes
// `results/<job>-t2`, and get_job then reports `auto`/`settled` for turn 2. It never closes the
// session. Red-on-revert: drop the `settle_delivered_turns` call from `settle_awarded` and turn 2
// stays `delivered` with nothing materialized.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_free_turn_two_delivery_settles_with_no_collect_call() {
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let session = session_on_relay(&daemon, 0).await;
    assert_eq!(
        context.store.unsettled_turn_job_ids().expect("work set"),
        vec![session.job_id.clone()],
        "a sent free turn is in the watcher's turn work set"
    );
    assert!(
        context
            .store
            .awarded_unsettled_job_ids()
            .expect("awarded")
            .is_empty(),
        "turn 1 is settled, so the job pass has nothing: only the turn pass can settle turn 2"
    );

    let result = deliver_turn_two(&daemon, &session, "turn two answer", None).await;

    // A result event that names ANOTHER job wakes the watcher but must not touch this session.
    let other = daemon
        .publish(
            &session.seller,
            &crate::gateway::EventDraft::new(
                crate::kinds::JOB_RESULT_KIND,
                vec![crate::gateway::TagSpec::new(["e", &hex(0x0dd), "", "root"])],
                "",
            ),
        )
        .await;
    settle_awarded(context, Some(&other)).await;
    assert_eq!(
        context
            .store
            .turn(&session.followup_id)
            .unwrap()
            .unwrap()
            .state,
        "sent",
        "a wake narrowed to another job must not settle this one"
    );

    settle_awarded(context, Some(&result)).await;

    let turn = context.store.turn(&session.followup_id).unwrap().unwrap();
    assert_eq!(turn.state, "collected", "the watcher settled turn 2");
    assert_eq!(turn.result_id.as_deref(), Some(result.id.to_hex().as_str()));
    let dest = context
        .home
        .root
        .join("results")
        .join(crate::session::collect_dir_name(&session.job_id, 2));
    assert_eq!(
        std::fs::read_to_string(dest.join(collect::INLINE_ANSWER_FILENAME)).expect("answer"),
        "turn two answer"
    );
    assert!(
        collect::free_collect_record_path(&context.home, &session.followup_id).exists(),
        "a free turn leaves its free collect record, keyed by the follow-up"
    );
    assert!(
        job_lifecycle::load_accepted_bind(&context.home, &session.followup_id)
            .unwrap()
            .is_some(),
        "the turn was accepted through the sealed turn path"
    );
    assert!(
        !context.home.root.join("payment-journal").exists(),
        "a free turn enters no payment path"
    );
    assert!(
        matches!(
            context.store.reservation(&session.followup_id).unwrap(),
            Some((reservations::ReservationState::Spent, 0))
        ),
        "a free turn settles to a zero spent row"
    );
    assert!(context.store.unsettled_turn_job_ids().unwrap().is_empty());
    assert_eq!(
        context
            .store
            .session_row(&session.job_id)
            .unwrap()
            .map(|(_, s)| s),
        Some("open".to_owned()),
        "the watcher never closes a session"
    );

    let settlement = settlement_of(context, &session.job_id).await;
    assert_eq!(settlement["mode"], json!("auto"), "{settlement}");
    assert_eq!(settlement["state"], json!("settled"), "{settlement}");
    assert_eq!(settlement["turn"], json!(2), "{settlement}");
    assert_eq!(
        settlement["results_path"],
        json!(dest.display().to_string()),
        "{settlement}"
    );

    // A later periodic or boot sweep (same function, no wake) finds nothing left to do.
    settle_awarded(context, None).await;
    assert_eq!(
        context
            .store
            .turn(&session.followup_id)
            .unwrap()
            .unwrap()
            .state,
        "collected"
    );
}

// ★ A forged priced turn costs NOTHING. Turn 2's result replays turn 1's payment request
// (`payment_id` = the job id, not the follow-up id). The periodic sweep finds it through its relay
// read, the sealed turn accept refuses it before any bind, budget or wallet step, and get_job reports
// `failed` for turn 2 with the refusal. The reservation stays held; nothing is materialized.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forged_turn_delivery_spends_nothing_and_reads_failed() {
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let session = session_on_relay(&daemon, 2).await;
    let replayed = crate::gateway::creq::build_seller_creq(
        &session.job_id,
        session.amount,
        "sat",
        &[crate::home::DEFAULT_MINT_URL.to_string()],
        &session.seller.public_key().to_hex(),
    )
    .expect("creq");
    deliver_turn_two(&daemon, &session, "turn two answer", Some(&replayed)).await;

    settle_awarded(context, None).await;

    let turn = context.store.turn(&session.followup_id).unwrap().unwrap();
    assert_eq!(
        turn.state, "delivered",
        "the sweep read the delivery (non-vacuity) but must not mark it collected"
    );
    assert!(
        job_lifecycle::load_accepted_bind(&context.home, &session.followup_id)
            .unwrap()
            .is_none(),
        "a refused turn writes no bind"
    );
    assert_eq!(
        BudgetGate::from_home(&context.home).expect("gate").spent(),
        0
    );
    assert!(!context.home.root.join("payment-journal").exists());
    assert!(
        !context
            .home
            .root
            .join("results")
            .join(crate::session::collect_dir_name(&session.job_id, 2))
            .exists()
    );
    assert!(
        matches!(
            context.store.reservation(&session.followup_id).unwrap(),
            Some((reservations::ReservationState::Reserved, 2))
        ),
        "a refused settle keeps the turn's reservation held"
    );
    let recorded = context
        .settle_failures
        .lock()
        .unwrap()
        .get(&session.followup_id)
        .cloned()
        .expect("the refusal is recorded under the follow-up id");
    let settlement = settlement_of(context, &session.job_id).await;
    assert_eq!(settlement["mode"], json!("auto"), "{settlement}");
    assert_eq!(settlement["state"], json!("failed"), "{settlement}");
    assert_eq!(settlement["turn"], json!(2), "{settlement}");
    assert_eq!(settlement["error"], json!(recorded), "{settlement}");
}

/// The pay step, replaced. Records which turns it was asked to pay, refuses the turns in `refuse`,
/// and models the sealed path's pays-once property the way the payment journal gives it: the first
/// call for a follow-up "sends", a later call finds it already sent. The check and the record are
/// separated by `delay`, so two calls that are NOT serialized by the money lock both send.
#[derive(Default)]
struct FakePay {
    refuse: BTreeSet<u32>,
    delay: Duration,
    calls: std::sync::Mutex<Vec<u32>>,
    sent: std::sync::Mutex<BTreeSet<String>>,
    sends: AtomicUsize,
    in_flight: AtomicUsize,
    overlapped: AtomicBool,
}

impl TurnPay for FakePay {
    fn pay<'a>(
        &'a self,
        _home: &'a MaxplayerHome,
        _gate: Option<&'a mut BudgetGate>,
        row: &'a BuyerTurn,
        _earlier: &'a [String],
    ) -> TurnPayFuture<'a> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(row.turn);
            if self.in_flight.fetch_add(1, Ordering::SeqCst) > 0 {
                self.overlapped.store(true, Ordering::SeqCst);
            }
            let already = self.sent.lock().unwrap().contains(&row.followup_id);
            tokio::time::sleep(self.delay).await;
            let result = if self.refuse.contains(&row.turn) {
                Err(collect::CollectError::Integrity(
                    "refused by the test".into(),
                ))
            } else {
                if !already {
                    self.sent.lock().unwrap().insert(row.followup_id.clone());
                    self.sends.fetch_add(1, Ordering::SeqCst);
                }
                Ok(collect::CollectOutcome {
                    pay: collect::CollectPayment::Free,
                    commit_oid: "c".repeat(40),
                    path: None,
                    files: Vec::new(),
                    agent_used: None,
                    model_used: None,
                })
            };
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            result
        })
    }
}

impl FakePay {
    fn calls(&self) -> Vec<u32> {
        self.calls.lock().unwrap().clone()
    }
}

const SELLER: &str = "5e115e115e115e115e115e115e115e115e115e115e115e115e115e115e115e11";

/// An awarded priced session job in the store; turn 1 settled when `turn_one_settled`.
fn seed_job(context: &BuyerContext, job: &str, turn_one_settled: bool) {
    let now = now_unix();
    context
        .store
        .record_award(job, &hex(0xc1a1), &hex(0xa3a2), SELLER, 100, now)
        .expect("award");
    context
        .store
        .reserve(job, 100, 1_000_000, now)
        .expect("reserve turn 1");
    if turn_one_settled {
        context
            .store
            .convert_to_spent(job, 100, now)
            .expect("turn 1 spent");
    }
}

/// A priced turn in `state`, its reservation held.
fn seed_turn(context: &BuyerContext, job: &str, turn: u32, state: &str) -> String {
    let now = now_unix();
    let followup = followup_of(job, turn);
    context
        .store
        .put_turn(&followup, job, turn, "{}", 100, now as u64 + 3_600, now)
        .expect("turn");
    let result = (state == "delivered").then(|| result_of(job, turn));
    context
        .store
        .set_turn_state(&followup, state, result.as_deref(), now)
        .expect("state");
    context
        .store
        .reserve(&followup, 100, 1_000_000, now)
        .expect("reserve turn");
    followup
}

fn reservation_state(context: &BuyerContext, id: &str) -> Option<reservations::ReservationState> {
    context
        .store
        .reservation(id)
        .unwrap()
        .map(|(state, _)| state)
}

// ★ STRICT TURN ORDER. Two delivered turns (only reachable through a bug or a crash, which is
// exactly when the order guard matters): turn 3 is never paid while turn 2 is outstanding — not
// when turn 2's settle is refused, not while turn 2 is still in flight, and not while turn 1 is
// unsettled — and when both can settle, one pass settles 2 then 3.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turns_settle_strictly_in_order() {
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;

    let job = hex(0x101);
    seed_job(context, &job, true);
    let two = seed_turn(context, &job, 2, "delivered");
    let three = seed_turn(context, &job, 3, "delivered");

    let refusing = FakePay {
        refuse: [2].into(),
        ..Default::default()
    };
    session_reply::settle_delivered_turns(context, None, &refusing).await;
    assert_eq!(
        refusing.calls(),
        vec![2],
        "turn 2 is tried first, and turn 3 never"
    );
    assert_eq!(
        reservation_state(context, &three),
        Some(reservations::ReservationState::Reserved)
    );
    assert!(context.settle_failures.lock().unwrap().contains_key(&two));
    // The settle body refuses out of order on its own too (the `collect turn=3` path):
    // turn 3 cannot be paid while turn 2 is outstanding, and the pay step is never entered.
    let row3 = context.store.turn(&three).unwrap().unwrap();
    let direct = FakePay::default();
    let refused = session_reply::settle_turn_with(context, &row3, &direct).await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.contains("collect turn 2 first")),
        "{refused:?}"
    );
    assert!(direct.calls().is_empty(), "{:?}", direct.calls());

    let paying = FakePay::default();
    session_reply::settle_delivered_turns(context, None, &paying).await;
    assert_eq!(paying.calls(), vec![2, 3], "one pass settles 2, then 3");
    for id in [&two, &three] {
        assert_eq!(context.store.turn(id).unwrap().unwrap().state, "collected");
        assert_eq!(
            reservation_state(context, id),
            Some(reservations::ReservationState::Spent)
        );
    }
    assert!(
        !context.settle_failures.lock().unwrap().contains_key(&two),
        "a successful settle clears the recorded refusal"
    );

    // Turn 2 still in flight (no result on the relay): turn 3's delivery waits.
    let job = hex(0x102);
    seed_job(context, &job, true);
    seed_turn(context, &job, 2, "sent");
    let three = seed_turn(context, &job, 3, "delivered");
    let waiting = FakePay::default();
    session_reply::settle_delivered_turns(context, None, &waiting).await;
    assert!(waiting.calls().is_empty(), "{:?}", waiting.calls());
    assert_eq!(
        reservation_state(context, &three),
        Some(reservations::ReservationState::Reserved)
    );

    // Turn 1 not settled yet: no later turn settles before it.
    let job = hex(0x103);
    seed_job(context, &job, false);
    let two = seed_turn(context, &job, 2, "delivered");
    let early = FakePay::default();
    session_reply::settle_delivered_turns(context, None, &early).await;
    assert!(early.calls().is_empty(), "{:?}", early.calls());
    assert_eq!(
        reservation_state(context, &two),
        Some(reservations::ReservationState::Reserved)
    );
}

// ★ WATCHER vs COLLECT RACE. A watcher pass and a manual `collect turn=2` (the RPC's turn path,
// `settle_turn`) start together for the same delivered turn, in both orders. The money lock
// serializes them, and the watcher re-reads the turn under the lock, so the turn is sent ONCE, the
// two pay steps never overlap, and the reservation flips once. When collect wins, the watcher does
// not even enter the pay step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watcher_racing_collect_pays_a_turn_exactly_once() {
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    for (n, watcher_first) in [(0x201, true), (0x202, false)] {
        let job = hex(n);
        seed_job(context, &job, true);
        let two = seed_turn(context, &job, 2, "delivered");
        let row = context.store.turn(&two).unwrap().unwrap();
        let pay = FakePay {
            delay: Duration::from_millis(150),
            ..Default::default()
        };
        let watcher = session_reply::settle_delivered_turns(context, None, &pay);
        let collect = session_reply::settle_turn_with(context, &row, &pay);
        let collected = if watcher_first {
            let ((), collected) = tokio::join!(watcher, collect);
            collected
        } else {
            let (collected, ()) = tokio::join!(collect, watcher);
            collected
        };
        assert!(collected.is_ok(), "{collected:?}");
        assert_eq!(
            pay.sends.load(Ordering::SeqCst),
            1,
            "watcher_first={watcher_first}"
        );
        assert!(
            !pay.overlapped.load(Ordering::SeqCst),
            "two pay steps ran at once (watcher_first={watcher_first})"
        );
        if !watcher_first {
            assert_eq!(
                pay.calls(),
                vec![2],
                "collect settled first: the watcher must re-read under the lock and skip"
            );
        }
        assert_eq!(
            context.store.turn(&two).unwrap().unwrap().state,
            "collected"
        );
        assert_eq!(
            reservation_state(context, &two),
            Some(reservations::ReservationState::Spent)
        );
    }
}

/// A RESULT event from `author` replying to `followup` on `job`.
fn turn_result_event(author: &Keys, job: &str, followup: &str) -> nostr_sdk::Event {
    use crate::gateway::{EventDraft, TagSpec};
    crate::gateway::nostr::event_builder(&EventDraft::new(
        crate::kinds::JOB_RESULT_KIND,
        vec![
            TagSpec::new(["e", job, "", "root"]),
            TagSpec::new(["e", followup, "", "reply"]),
        ],
        "",
    ))
    .expect("builder")
    .sign_with_keys(author)
    .expect("sign")
}

// ★ REVIEW HOLD, exactly as turn 1. A turn whose delivery review failed or timed out is filed under
// the OFFER (`review-job-status/<job>.json`, subject.event = the turn's result id). The background
// watcher never retries it on its own (no unbounded paid reviewer calls), and get_job reports
// `failed` with the review's detail. A held status for an earlier, settled turn is history and
// holds nothing. A NEW result from the awarded seller answering this follow-up replaces the held
// one and is settled; the same from any other author is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_held_turn_is_not_retried_in_the_background() {
    let daemon = Daemon::start(true).await;
    let context = &daemon.context;
    let seller = Keys::generate();
    let seller_hex = seller.public_key().to_hex();
    let job = hex(0x301);
    let now = now_unix();
    context
        .store
        .record_award(&job, &hex(0xc1a1), &hex(0xa3a2), &seller_hex, 100, now)
        .expect("award");
    context
        .store
        .convert_to_spent(&job, 100, now)
        .expect("turn 1 spent");
    let two = seed_turn(context, &job, 2, "delivered");
    let held = |event: String, state: &str, detail: &str| {
        crate::review::state::write(
            &context.home.root,
            &crate::review::Subject {
                offer: job.clone(),
                event,
                kind: crate::kinds::JOB_RESULT_KIND,
                commit: None,
            },
            state,
            detail,
        )
        .expect("review status");
    };
    held(result_of(&job, 2), "error", "review timed out");

    let pay = FakePay::default();
    for _ in 0..3 {
        session_reply::settle_delivered_turns(context, None, &pay).await;
    }
    let stranger = Keys::generate();
    session_reply::settle_delivered_turns(
        context,
        Some(&turn_result_event(&stranger, &job, &two)),
        &pay,
    )
    .await;
    assert!(
        pay.calls().is_empty(),
        "a held turn is never retried by the watcher: {:?}",
        pay.calls()
    );
    assert_eq!(
        reservation_state(context, &two),
        Some(reservations::ReservationState::Reserved)
    );
    let hint = settlement::hint(&settlement::facts(context, &job, true, true).expect("facts"));
    assert_eq!(hint["mode"], json!("auto"), "{hint}");
    assert_eq!(hint["state"], json!("failed"), "{hint}");
    assert_eq!(hint["turn"], json!(2), "{hint}");
    assert_eq!(hint["error"], json!("review timed out"), "{hint}");

    // A replacement result from the awarded seller, answering this follow-up, is settled.
    session_reply::settle_delivered_turns(
        context,
        Some(&turn_result_event(&seller, &job, &two)),
        &pay,
    )
    .await;
    assert_eq!(pay.calls(), vec![2]);
    assert_eq!(
        context.store.turn(&two).unwrap().unwrap().state,
        "collected"
    );

    // Turn 3: the job's status file still names turn 2's (now settled) result: history, no hold.
    held(result_of(&job, 2), "error", "an old timeout");
    let three = seed_turn(context, &job, 3, "delivered");
    context
        .store
        .set_turn_state(&two, "collected", Some(&result_of(&job, 2)), now)
        .unwrap();
    session_reply::settle_delivered_turns(context, None, &pay).await;
    assert_eq!(
        pay.calls(),
        vec![2, 3],
        "an earlier turn's review status holds nothing"
    );
    assert_eq!(
        context.store.turn(&three).unwrap().unwrap().state,
        "collected"
    );
}

/// `reply` on `session.job_id`; `Err` carries the refusal text.
async fn reply_to(context: &Arc<BuyerContext>, job_id: &str) -> Result<Value, String> {
    let response = session_reply::reply(
        context,
        json!(1),
        json!({ "job_id": job_id, "text": "and one more thing" }),
    )
    .await;
    match (response.result, response.error) {
        (Some(result), None) => Ok(result),
        (_, Some(error)) => Err(error.message),
        (None, None) => Err("empty response".into()),
    }
}

/// `[sessions] enabled = false` on the daemon: `reply` and `collect turn=2` are refused with the
/// disabled text.
#[tokio::test]
async fn sessions_off_refuses_reply_and_turn_two_collect() {
    let relay = LocalRelay::new(RelayBuilder::default());
    relay.run().await.expect("relay run");
    let root = tempfile::tempdir().expect("tempdir");
    let mut home = bootstrap_home(root.path()).expect("bootstrap home");
    home.config.relay_url = relay.url().await.to_string();
    home.config.sessions.enabled = Some(false);
    let (_lock, context, _socket) = bootstrap(home).await.expect("buyer bootstrap");
    let job = hex(0x0ff);
    for (method, params) in [
        ("reply", json!({ "job_id": job, "text": "more" })),
        ("collect", json!({ "job_id": job, "turn": 2 })),
    ] {
        let request = protocol::Request {
            method: method.into(),
            params,
            id: json!(1),
        };
        let error = dispatch(&context, request).await.error.expect(method);
        assert_eq!(error.message, session_reply::disabled(), "{method}");
    }
}

/// `reply` refused locally: still exactly one turn row, nothing new signed or reserved.
fn assert_nothing_started(context: &BuyerContext, session: &Session) {
    let turns = context.store.session_turns(&session.job_id).unwrap();
    assert_eq!(
        turns.len(),
        1,
        "a refused reply stores no new turn: {turns:?}"
    );
    assert_eq!(turns[0].followup_id, session.followup_id);
}

// ★ REPLY WHILE TURN 2 SETTLES. Turn 2 is delivered and the delivery watcher has not run yet (the
// few seconds #1268 leaves). `reply` refuses, but must NOT tell the agent to collect: the daemon is
// about to settle it, and get_job.settlement says `auto`/`settling` for the same turn. Once the
// settle is refused (recorded by the watcher) or the turn's funds are no longer held, the daemon
// will not settle it, and `reply` points at `collect` for that turn with the reason get_job shows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reply_says_settling_until_the_daemon_cannot_settle_the_turn() {
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let session = session_on_relay(&daemon, 2).await;
    deliver_turn_two(&daemon, &session, "turn two answer", None).await;

    let refused = reply_to(context, &session.job_id).await.unwrap_err();
    assert_eq!(
        refused,
        "turn 2 is still settling (the daemon settles it automatically); check get_job \
         settlement and retry reply shortly"
    );
    let settlement = settlement_of(context, &session.job_id).await;
    assert_eq!(
        (
            &settlement["mode"],
            &settlement["state"],
            &settlement["turn"]
        ),
        (&json!("auto"), &json!("settling"), &json!(2)),
        "reply and get_job.settlement agree: {settlement}"
    );
    assert_nothing_started(context, &session);

    // The watcher's settle was refused: it is recorded per follow-up, get_job reads `failed`.
    settlement::note_refusal(
        context,
        &session.followup_id,
        Some("payment request mint not accepted".into()),
    );
    let refused = reply_to(context, &session.job_id).await.unwrap_err();
    assert_eq!(
        refused,
        "turn 2 could not settle automatically (failed: payment request mint not accepted); run \
         collect for turn 2, then retry reply"
    );
    assert_eq!(
        settlement_of(context, &session.job_id).await["state"],
        json!("failed")
    );
    assert_nothing_started(context, &session);

    // No funds held for the turn: outside the watcher's work set, get_job reads `collect_required`.
    settlement::note_refusal(context, &session.followup_id, None);
    context
        .store
        .release(&session.followup_id, now_unix())
        .expect("release");
    let refused = reply_to(context, &session.job_id).await.unwrap_err();
    assert!(
        refused.starts_with("turn 2 could not settle automatically (collect_required")
            && refused.ends_with("run collect for turn 2, then retry reply"),
        "{refused}"
    );
    assert_eq!(
        settlement_of(context, &session.job_id).await["state"],
        json!("collect_required")
    );
    assert_nothing_started(context, &session);
}

// ★ REPLY ON A REVIEW-HELD TURN. A turn whose delivery review is still running is settled by the
// daemon once it passes: `reply` says settling. One whose review timed out is never retried in the
// background: `reply` points at `collect` with the review's detail, as get_job.settlement does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reply_on_a_review_held_turn_points_at_collect_with_the_reason() {
    let daemon = Daemon::start(true).await;
    let context = &daemon.context;
    let session = session_on_relay(&daemon, 2).await;
    let result = deliver_turn_two(&daemon, &session, "turn two answer", None).await;
    let held = |state: &str, detail: &str| {
        crate::review::state::write(
            &context.home.root,
            &crate::review::Subject {
                offer: session.job_id.clone(),
                event: result.id.to_hex(),
                kind: crate::kinds::JOB_RESULT_KIND,
                commit: None,
            },
            state,
            detail,
        )
        .expect("review status");
    };

    held("pending", "reviewing");
    let refused = reply_to(context, &session.job_id).await.unwrap_err();
    assert!(refused.starts_with("turn 2 is still settling"), "{refused}");
    assert_nothing_started(context, &session);

    held("error", "review timed out");
    let refused = reply_to(context, &session.job_id).await.unwrap_err();
    assert_eq!(
        refused,
        "turn 2 could not settle automatically (failed: review timed out); run collect for turn \
         2, then retry reply"
    );
    let settlement = settlement_of(context, &session.job_id).await;
    assert_eq!(
        (&settlement["state"], &settlement["error"]),
        (&json!("failed"), &json!("review timed out")),
        "{settlement}"
    );
    assert_nothing_started(context, &session);
}

// RC3-02 (v0.7.3-rc3 external review, advisor r1 Medium): the SESSION turn-failure release runs
// before the job-level gate (`release_on_failure_feedback` returns on `on_turn_feedback`), so it must
// authorize on a VERIFIED author itself. A same-id redelivery (the awarded seller's genuine feedback
// for one turn, retargeted at another and keeping its id + signature) and a flipped-signature copy
// must not release the turn; the genuine event still does.
// Red-on-revert: compare `event.pubkey` again in `on_turn_feedback` and the turn is released.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unverifiable_turn_failure_does_not_release_the_turn() {
    use crate::gateway::{EventDraft, TagSpec};
    use nostr_sdk::JsonUtil;
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let seller = Keys::generate();
    let job = hex(0x5e55);
    let now = now_unix();
    context
        .store
        .record_award(&job, &hex(0xc1a1), &hex(0xa3a2), &seller.public_key().to_hex(), 100, now)
        .expect("award");
    let victim = seed_turn(context, &job, 2, "pending");
    let other = seed_turn(context, &job, 3, "pending");
    let failure_for = |followup: &str| {
        crate::gateway::nostr::event_builder(&EventDraft::new(
            crate::kinds::JOB_FEEDBACK_KIND,
            vec![
                TagSpec::new(["e", job.as_str(), "", "root"]),
                TagSpec::new(["e", followup, "", "reply"]),
                TagSpec::new(["status", "error"]),
                TagSpec::new(["reason_code", "execution_failed"]),
            ],
            "turn failed",
        ))
        .expect("builder")
        .sign_with_keys(&seller)
        .expect("sign")
    };
    let edit = |event: &nostr_sdk::Event, f: &dyn Fn(&mut serde_json::Value)| {
        let mut value = serde_json::to_value(event).expect("json");
        f(&mut value);
        nostr_sdk::Event::from_json(value.to_string()).expect("reparse (no verify)")
    };

    // The seller's genuine failure for turn 3, retargeted at turn 2 (same id + signature).
    let elsewhere = failure_for(&other);
    let same_id = edit(&elsewhere, &|v| {
        for tag in v["tags"].as_array_mut().unwrap() {
            if tag[3] == "reply" {
                tag[1] = serde_json::Value::String(victim.clone());
            }
        }
    });
    assert_eq!(same_id.id, elsewhere.id);
    let genuine = failure_for(&victim);
    let bad_sig = edit(&genuine, &|v| {
        let sig = v["sig"].as_str().unwrap().to_owned();
        let flipped = if sig.starts_with('0') { "1" } else { "0" };
        v["sig"] = serde_json::Value::String(format!("{flipped}{}", &sig[1..]));
    });

    for (label, event) in [("same-id redelivery", &same_id), ("flipped signature", &bad_sig)] {
        assert!(event.verify().is_err(), "{label} must not verify");
        session_reply::on_turn_feedback(context, event).await;
        assert_eq!(
            reservation_state(context, &victim),
            Some(reservations::ReservationState::Reserved),
            "{label}: the turn's reservation must stay held"
        );
        assert_eq!(context.store.turn(&victim).unwrap().unwrap().state, "pending", "{label}");
    }

    // Non-vacuity: the genuine failure from the awarded seller releases the turn.
    session_reply::on_turn_feedback(context, &genuine).await;
    assert_eq!(
        reservation_state(context, &victim),
        Some(reservations::ReservationState::Released)
    );
    assert_eq!(context.store.turn(&victim).unwrap().unwrap().state, "refused");
}

// ★ REVIEWER THROTTLE (rate_limited, queue_full, stale_request). The reviewer refuses these before
// any provider call, so the watcher retries them itself once the backoff from the status's
// `updated_unix` has passed, unlike a timeout or provider error, which stays held for an explicit
// collect. While it waits, get_job reads `settling`, not `failed`.
const THROTTLED: &str =
    "review: reviewer error (rate_limited); next step blocked; explicit retry available";

fn write_hold(context: &BuyerContext, job: &str, event: &str, state: &str, detail: &str) {
    crate::review::state::write(
        &context.home.root,
        &crate::review::Subject {
            offer: job.to_owned(),
            event: event.to_owned(),
            kind: crate::kinds::JOB_RESULT_KIND,
            commit: None,
        },
        state,
        detail,
    )
    .expect("review status");
}

/// Move the job's held review status `secs` into the past, as if it had been written then.
fn age_hold(context: &BuyerContext, job: &str, secs: u64) {
    let path = context
        .home
        .root
        .join("review-job-status")
        .join(format!("{job}.json"));
    let mut status: crate::review::state::Status =
        serde_json::from_slice(&std::fs::read(&path).expect("hold")).expect("status");
    status.updated_unix -= secs;
    std::fs::write(&path, serde_json::to_vec(&status).expect("json")).expect("write hold");
}

fn throttle_tries(context: &BuyerContext, event: &str) -> u32 {
    context.throttle_retries.lock().unwrap().tries(event)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_throttled_turn_review_is_retried_by_the_watcher_after_its_backoff() {
    let daemon = Daemon::start(true).await;
    let context = &daemon.context;
    let seller = Keys::generate();
    let job = hex(0x302);
    let now = now_unix();
    context
        .store
        .record_award(
            &job,
            &hex(0xc1a2),
            &hex(0xa3a3),
            &seller.public_key().to_hex(),
            100,
            now,
        )
        .expect("award");
    context
        .store
        .convert_to_spent(&job, 100, now)
        .expect("turn 1 spent");
    let two = seed_turn(context, &job, 2, "delivered");
    let result = result_of(&job, 2);
    let pay = FakePay::default();

    // A timeout, however old, stays held: explicit collect only.
    write_hold(context, &job, &result, "error", "review timed out");
    age_hold(context, &job, 10_000);
    session_reply::settle_delivered_turns(context, None, &pay).await;
    assert!(
        pay.calls().is_empty(),
        "a timeout is not retried in the background"
    );

    // A fresh throttle waits out its backoff, and get_job says the daemon is on it.
    write_hold(context, &job, &result, "error", THROTTLED);
    session_reply::settle_delivered_turns(context, None, &pay).await;
    assert!(pay.calls().is_empty(), "not before the first backoff");
    let hint = settlement::hint(&settlement::facts(context, &job, true, true).expect("facts"));
    assert_eq!(
        (&hint["state"], &hint["turn"], &hint["error"]),
        (&json!("settling"), &json!(2), &json!(THROTTLED)),
        "{hint}"
    );

    // Once due, the watcher retries the turn's settle (review included) by itself.
    age_hold(context, &job, 70);
    session_reply::settle_delivered_turns(context, None, &pay).await;
    assert_eq!(pay.calls(), vec![2], "retried once its backoff passed");
    assert_eq!(throttle_tries(context, &result), 1);
    assert_eq!(
        context.store.turn(&two).unwrap().unwrap().state,
        "collected"
    );
}

// Turn 1 goes through the same gate in `settle_awarded`: a due throttle passes the hold (one try
// counted, then the real settle path runs), a fresh one or a timeout does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_throttled_turn_one_review_passes_the_watcher_hold_after_its_backoff() {
    let daemon = Daemon::start(true).await;
    let context = &daemon.context;
    let seller = Keys::generate();
    let job = hex(0x304);
    let result = result_of(&job, 1);
    let now = now_unix();
    context
        .store
        .reserve(&job, 100, 1_000_000, now)
        .expect("reserve");
    context
        .store
        .record_award(
            &job,
            &hex(0xc1a4),
            &hex(0xa3a4),
            &seller.public_key().to_hex(),
            100,
            now,
        )
        .expect("award");
    assert_eq!(
        context.store.awarded_unsettled_job_ids().expect("work set"),
        vec![job.clone()],
        "the job is in the watcher's work set, so a held review is what stops it"
    );

    write_hold(context, &job, &result, "error", "review timed out");
    age_hold(context, &job, 10_000);
    settle_awarded(context, None).await;
    assert_eq!(throttle_tries(context, &result), 0, "a timeout stays held");

    write_hold(context, &job, &result, "error", THROTTLED);
    settle_awarded(context, None).await;
    assert_eq!(
        throttle_tries(context, &result),
        0,
        "not before the first backoff"
    );
    let hint = settlement::hint(&settlement::facts(context, &job, true, true).expect("facts"));
    assert_eq!(
        (&hint["state"], &hint["turn"]),
        (&json!("settling"), &json!(1)),
        "{hint}"
    );

    age_hold(context, &job, 70);
    settle_awarded(context, None).await;
    assert_eq!(
        throttle_tries(context, &result),
        1,
        "the due retry passed the hold"
    );
    // Nothing new was written (no delivery on the relay), so the next try waits for the second
    // backoff instead of firing on every pass.
    settle_awarded(context, None).await;
    assert_eq!(
        throttle_tries(context, &result),
        1,
        "the second try waits for its own backoff"
    );
}


/// Like a live reviewer throttle: every call records the throttle as the turn's review hold and
/// refuses with it, so the watcher also records a settle refusal, as in production.
#[derive(Default)]
struct ThrottledPay {
    calls: std::sync::Mutex<Vec<u32>>,
}

impl TurnPay for ThrottledPay {
    fn pay<'a>(
        &'a self,
        home: &'a MaxplayerHome,
        _gate: Option<&'a mut BudgetGate>,
        row: &'a BuyerTurn,
        _earlier: &'a [String],
    ) -> TurnPayFuture<'a> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(row.turn);
            crate::review::state::write(
                &home.root,
                &crate::review::Subject {
                    offer: row.job_id.clone(),
                    event: result_of(&row.job_id, row.turn),
                    kind: crate::kinds::JOB_RESULT_KIND,
                    commit: None,
                },
                "error",
                THROTTLED,
            )
            .expect("review status");
            Err(collect::CollectError::Integrity(format!("accept: {THROTTLED}")))
        })
    }
}

/// Let `secs` pass for the watcher's throttle retries: the held status and every try's start.
fn rewind(context: &BuyerContext, job: &str, secs: u64) {
    age_hold(context, job, secs);
    context.throttle_retries.lock().unwrap().rewind(secs);
}

// ★ advisor r1 #1/#7: a LIVE throttle (the watcher's own settle hit it, so a settle refusal is
// recorded too) reads `settling` while tries remain; each due try re-runs the settle; after the
// last one the 7th is not taken and get_job says collect; a replacement result still settles.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_throttle_reads_settling_until_its_tries_run_out() {
    let daemon = Daemon::start(true).await;
    let context = &daemon.context;
    let seller = Keys::generate();
    let job = hex(0x306);
    let now = now_unix();
    context
        .store
        .record_award(
            &job,
            &hex(0xc1a6),
            &hex(0xa3a6),
            &seller.public_key().to_hex(),
            100,
            now,
        )
        .expect("award");
    context
        .store
        .convert_to_spent(&job, 100, now)
        .expect("turn 1 spent");
    let two = seed_turn(context, &job, 2, "delivered");
    let result = result_of(&job, 2);
    let throttled = ThrottledPay::default();
    let calls = || throttled.calls.lock().unwrap().len();
    let hint = || settlement::hint(&settlement::facts(context, &job, true, true).expect("facts"));

    session_reply::settle_delivered_turns(context, None, &throttled).await;
    assert_eq!(calls(), 1, "the first settle hit the throttle");
    let settling = hint();
    assert_eq!(
        (&settling["state"], &settling["turn"], &settling["error"]),
        (&json!("settling"), &json!(2), &json!(THROTTLED)),
        "a recorded settle refusal does not hide the retry: {settling}"
    );

    for (n, delay) in settlement::THROTTLE_RETRY_DELAYS_SECS.iter().enumerate() {
        session_reply::settle_delivered_turns(context, None, &throttled).await;
        assert_eq!(calls(), n + 1, "try {} waits for its backoff", n + 1);
        rewind(context, &job, *delay);
        session_reply::settle_delivered_turns(context, None, &throttled).await;
        assert_eq!(calls(), n + 2, "try {} re-ran the settle", n + 1);
        assert_eq!(throttle_tries(context, &result), n as u32 + 1);
    }
    rewind(context, &job, 10_000);
    session_reply::settle_delivered_turns(context, None, &throttled).await;
    assert_eq!(calls(), 7, "no 7th try");
    let failed = hint();
    assert_eq!((&failed["state"], &failed["turn"]), (&json!("failed"), &json!(2)), "{failed}");
    assert!(
        failed["note"].as_str().unwrap().contains("does not retry that on its own"),
        "{failed}"
    );

    let pay = FakePay::default();
    session_reply::settle_delivered_turns(
        context,
        Some(&turn_result_event(&seller, &job, &two)),
        &pay,
    )
    .await;
    assert_eq!(pay.calls(), vec![2], "a replacement result is settled after the tries ran out");
    assert_eq!(context.store.turn(&two).unwrap().unwrap().state, "collected");
}

// ★ advisor r1 #7: `reply` on a turn the watcher will retry after a live throttle (hold AND
// settle refusal) waits instead of pointing at collect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reply_waits_on_a_live_throttle() {
    let daemon = Daemon::start(true).await;
    let context = &daemon.context;
    let session = session_on_relay(&daemon, 2).await;
    let result = deliver_turn_two(&daemon, &session, "turn two answer", None).await;
    crate::review::state::write(
        &context.home.root,
        &crate::review::Subject {
            offer: session.job_id.clone(),
            event: result.id.to_hex(),
            kind: crate::kinds::JOB_RESULT_KIND,
            commit: None,
        },
        "error",
        THROTTLED,
    )
    .expect("review status");
    settlement::note_refusal(
        context,
        &session.followup_id,
        Some(format!("accept: {THROTTLED}")),
    );
    let refused = reply_to(context, &session.job_id).await.unwrap_err();
    assert!(refused.starts_with("turn 2 is still settling"), "{refused}");
    assert_nothing_started(context, &session);
}


// ★ advisor r2 #2/#5: the watcher looks at a due throttle, then waits for the money lock held by a
// concurrent collect, which re-runs the review into a timeout. Under the lock the watcher sees the
// hold changed and settles nothing, and the skipped pass costs no try.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_changed_while_waiting_for_the_money_lock_is_not_retried() {
    let daemon = Daemon::start(true).await;
    let context = &daemon.context;
    let seller = Keys::generate();
    let job = hex(0x308);
    let now = now_unix();
    context
        .store
        .record_award(
            &job,
            &hex(0xc1a8),
            &hex(0xa3a8),
            &seller.public_key().to_hex(),
            100,
            now,
        )
        .expect("award");
    context
        .store
        .convert_to_spent(&job, 100, now)
        .expect("turn 1 spent");
    seed_turn(context, &job, 2, "delivered");
    let result = result_of(&job, 2);
    write_hold(context, &job, &result, "error", THROTTLED);
    age_hold(context, &job, 70);

    let pay = Arc::new(FakePay::default());
    let guard = context.money_lock.lock().await;
    let watcher = {
        let context = daemon.context.clone();
        let pay = pay.clone();
        tokio::spawn(async move {
            session_reply::settle_delivered_turns(&context, None, &*pay).await;
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!watcher.is_finished(), "the watcher waits for the money lock");
    write_hold(context, &job, &result, "error", "review timed out");
    drop(guard);
    watcher.await.expect("watcher pass");
    assert!(pay.calls().is_empty(), "no settle past a hold written meanwhile");
    assert_eq!(throttle_tries(context, &result), 0, "a skipped pass costs no try");
}


/// The job's turn-1 hold as the watcher reads it.
fn job_hold(context: &BuyerContext, job: &str) -> crate::review::state::Status {
    settlement::auto_settle_review_hold(context, job)
        .expect("hold read")
        .expect("a hold")
}

/// Use up every throttle try for the hold the watcher currently reads on `job` (turn 1 or a turn).
fn exhaust_tries(context: &BuyerContext, job: &str, status: impl Fn() -> crate::review::state::Status) {
    for _ in 0..settlement::THROTTLE_RETRY_DELAYS_SECS.len() {
        rewind(context, job, 10_000);
        assert!(settlement::take_throttle_retry(context, &status()).is_some());
    }
}

// ★ advisor r3 #3/#4: get_job leaves a throttle to the watcher exactly when the watcher owns it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_job_knows_which_throttle_the_watcher_owns() {
    let daemon = Daemon::start(true).await;
    let context = &daemon.context;
    let seller = Keys::generate();
    let now = now_unix();
    let award = |job: &str, n: u64| {
        context
            .store
            .record_award(
                job,
                &hex(0xc100 + n),
                &hex(0xa300 + n),
                &seller.public_key().to_hex(),
                100,
                now,
            )
            .expect("award");
    };

    // Turn 1, reserved: owned while it is a throttle with tries left.
    let one = hex(0x30a);
    let result = result_of(&one, 1);
    context.store.reserve(&one, 100, 1_000_000, now).expect("reserve");
    award(&one, 0xa);
    write_hold(context, &one, &result, "error", THROTTLED);
    assert_eq!(settlement::watcher_throttle_retry(context, &one), Some(result.clone()));
    // ★ advisor r4 #1: a watcher that has made no settle pass for WATCHER_STALL_SECS (wedged or
    // dead) no longer owns it; its next pass, even one that settles nothing, takes it back.
    let stall = settlement::WATCHER_STALL_SECS + 1;
    context
        .watcher_pass_unix
        .store(now_unix() - stall, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(settlement::watcher_throttle_retry(context, &one), None, "stalled watcher");
    settle_awarded(context, None).await;
    assert_eq!(settlement::watcher_throttle_retry(context, &one), Some(result.clone()));
    write_hold(context, &one, &result, "error", "review timed out");
    assert_eq!(settlement::watcher_throttle_retry(context, &one), None, "not a throttle");
    write_hold(context, &one, &result, "error", THROTTLED);
    exhaust_tries(context, &one, || job_hold(context, &one));
    assert_eq!(settlement::watcher_throttle_retry(context, &one), None, "every try used");

    // Turn 1 without a reservation (a manual award, or settled): not the watcher's.
    let manual = hex(0x30c);
    award(&manual, 0xc);
    write_hold(context, &manual, &result_of(&manual, 1), "error", THROTTLED);
    assert_eq!(settlement::watcher_throttle_retry(context, &manual), None);

    // Turn 2: owned only once turn 1 is settled, while turn 2 is delivered and its price held.
    // (Turn 1 not reserved here: a reserved, unsettled turn 1 is the turn-1 case above.)
    let two_job = hex(0x30e);
    award(&two_job, 0xe);
    let two = seed_turn(context, &two_job, 2, "delivered");
    let two_result = result_of(&two_job, 2);
    write_hold(context, &two_job, &two_result, "error", THROTTLED);
    assert_eq!(
        settlement::watcher_throttle_retry(context, &two_job),
        None,
        "turn 1 is not settled yet, so the watcher's turn pass does not run"
    );
    context.store.reserve(&two_job, 100, 1_000_000, now).expect("reserve");
    context.store.convert_to_spent(&two_job, 100, now).expect("turn 1 spent");
    assert_eq!(
        settlement::watcher_throttle_retry(context, &two_job),
        Some(two_result.clone())
    );
    context
        .store
        .set_turn_state(&two, "collected", Some(&two_result), now)
        .expect("collected");
    assert_eq!(settlement::watcher_throttle_retry(context, &two_job), None, "settled");
}

// ★ advisor r3 #2/#5: turn 1. While the watcher waits for the money lock, a collect either clears
// the hold (the review passed) or settles the job. Neither costs the watcher a try, and a settled
// job is not settled again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_one_hold_cleared_or_settled_while_waiting_for_the_money_lock_costs_no_try() {
    let daemon = Daemon::start(true).await;
    let context = &daemon.context;
    let seller = Keys::generate();
    let job = hex(0x310);
    let result = result_of(&job, 1);
    let now = now_unix();
    context.store.reserve(&job, 100, 1_000_000, now).expect("reserve");
    context
        .store
        .record_award(
            &job,
            &hex(0xc110),
            &hex(0xa310),
            &seller.public_key().to_hex(),
            100,
            now,
        )
        .expect("award");
    let hold_path = context
        .home
        .root
        .join("review-job-status")
        .join(format!("{job}.json"));
    let race = |meanwhile: Box<dyn FnOnce() + Send>| {
        let context = daemon.context.clone();
        async move {
            let guard = context.money_lock.lock().await;
            let watcher = {
                let context = context.clone();
                tokio::spawn(async move { settle_awarded(&context, None).await })
            };
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!watcher.is_finished(), "the watcher waits for the money lock");
            meanwhile();
            drop(guard);
            watcher.await.expect("watcher pass");
        }
    };

    // The hold is cleared (a collect's review passed).
    write_hold(context, &job, &result, "error", THROTTLED);
    age_hold(context, &job, 70);
    let path = hold_path.clone();
    race(Box::new(move || std::fs::remove_file(path).expect("clear hold"))).await;
    assert_eq!(throttle_tries(context, &result), 0, "no hold left to retry");

    // The job is settled (a collect paid it).
    write_hold(context, &job, &result, "error", THROTTLED);
    age_hold(context, &job, 70);
    let store_context = daemon.context.clone();
    let settled_job = job.clone();
    race(Box::new(move || {
        store_context
            .store
            .convert_to_spent(&settled_job, 100, now_unix())
            .expect("settled meanwhile");
    }))
    .await;
    assert_eq!(throttle_tries(context, &result), 0, "a settled job is left alone");
}


// ★ advisor r4 #2: get_job's settlement reports the turn the watcher settles: the live retry of a
// turn, not its failed attempt (even one with a later deadline), and after the retry settles still
// the retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_settlement_hint_reports_the_live_retry_of_a_turn_not_its_failed_attempt() {
    let daemon = Daemon::start(true).await;
    let context = &daemon.context;
    let job = hex(0x320);
    let now = now_unix();
    let failed = hex(0xf320);
    context
        .store
        .put_turn(&failed, &job, 2, "{}", 100, now as u64 + 7_200, now)
        .expect("failed attempt");
    context
        .store
        .set_turn_state(&failed, "no_response", None, now)
        .expect("no_response");
    let latest = || {
        let turn = settlement::facts(context, &job, true, true)
            .expect("facts")
            .latest_turn
            .expect("a turn");
        (turn.turn, turn.state)
    };
    assert_eq!(latest(), (2, "no_response".to_owned()), "only the failed attempt");
    let retry = seed_turn(context, &job, 2, "delivered");
    assert_eq!(latest(), (2, "delivered".to_owned()), "the live retry");
    context
        .store
        .set_turn_state(&retry, "collected", Some(&result_of(&job, 2)), now)
        .expect("collected");
    assert_eq!(latest(), (2, "collected".to_owned()), "the settled retry");
    // A later failed turn still shows once nothing is left to settle.
    let three = hex(0xf321);
    context
        .store
        .put_turn(&three, &job, 3, "{}", 100, now as u64 + 3_600, now)
        .expect("turn 3");
    context
        .store
        .set_turn_state(&three, "refused", None, now)
        .expect("refused");
    assert_eq!(latest(), (3, "refused".to_owned()));
}



// 0.8.2 failure-path soak: three hook sellers refused an oversized turn 2 and each had a specific
// reason (`answer is 5950 bytes, over the 4076-byte inline cap`), but the buyer kept only the
// `status`/`reason_code` tags, so get_job, the swarm outcome and the log all said a bare
// `refused`. The watcher now keeps the code and the seller's text on the turn and every reader
// shows it. Red-on-revert: drop the `seller_failure::save` call from `on_turn_feedback` and the
// stored failure, `session.refusal` and the swarm reason are all gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_turn_two_keeps_and_shows_the_sellers_reason() {
    use crate::gateway::{ReasonCode, TagSpec};
    use swarm::SwarmIo as _;
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let session = session_on_relay(&daemon, 100).await;
    let fid = session.followup_id.clone();
    let buyer_hex = daemon.buyer().public_key().to_hex();
    let seller_hex = session.seller.public_key().to_hex();
    let said = "seller's agent replied, but the reply is over the inline answer limit, so it was not \
                delivered; the session stays open: ask for a shorter reply";
    let hook = "hook said: answer is 5950 bytes, over the 4076-byte inline cap";
    let mut draft = crate::gateway::error_draft(
        &session.job_id,
        &buyer_hex,
        &seller_hex,
        ReasonCode::DeliveryFailed,
        format!("{said}\n{hook} (follow-up {fid})"),
    );
    draft
        .tags
        .push(TagSpec::new(["e", fid.as_str(), "", "reply"]));
    let feedback = daemon.publish(&session.seller, &draft).await;

    // The watcher's own entry point for a seller feedback.
    release_on_failure_feedback(context, &feedback).await;
    assert_eq!(context.store.turn(&fid).unwrap().unwrap().state, "refused");
    assert_eq!(
        reservation_state(context, &fid),
        Some(reservations::ReservationState::Released)
    );
    let stored = context
        .store
        .seller_failure(&fid)
        .unwrap()
        .expect("the turn's failure is kept");
    assert_eq!(stored.reason_code, "delivery_failed");
    assert_eq!(stored.feedback_id, feedback.id.to_hex());
    assert_eq!(
        stored.reason.as_deref(),
        Some(format!("{said} {hook} (follow-up {fid})").as_str()),
        "kept on one line"
    );

    // get_job: the current turn's refusal, its own words, without the follow-up id.
    let read = get_job(context, json!(1), json!({ "job_id": session.job_id }))
        .await
        .result
        .expect("get_job returns a view");
    assert_eq!(read["session"]["turn"], json!(2), "{read}");
    assert_eq!(read["session"]["turn_status"], json!("refused"), "{read}");
    assert_eq!(
        read["session"]["refusal"],
        json!({"reason_code": "delivery_failed", "reason": format!("{said} {hook}")}),
        "{read}"
    );
    assert!(
        read["claims"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["reason"]
                .as_str()
                .is_some_and(|r| r.contains("5950 bytes"))),
        "the error claim carries the seller's text: {read}"
    );
    assert!(
        read["settlement"]["note"]
            .as_str()
            .unwrap()
            .contains(&format!(
                "(refused: the seller said delivery_failed: {said} {hook})"
            )),
        "{}",
        read["settlement"]
    );

    // swarm_job_status reads the task outcome the engine writes from this reason.
    let io = swarm::DaemonIo::new(context.clone(), buyer_hex);
    match io
        .turn(&session.job_id, &fid)
        .await
        .expect("turn view")
        .progress
    {
        swarm::Progress::Failed {
            reason,
            released,
            session_open,
        } => {
            assert!(released);
            assert!(session_open, "the seller keeps its session parked");
            assert_eq!(
                reason,
                format!("turn 2: refused — delivery_failed: {said} {hook}")
            );
        }
        other => panic!("turn 2 must read failed, got {other:?}"),
    }
}

// #1472 review (advisor-2 r1) H1 + L1. The seller's `reason_code` on a follow-up is checked against
// no known set and reaches log lines, `get_job` and swarm outcomes: anything but a short token is
// kept as `unknown`; invisible format characters (bidi overrides, zero-width) are dropped from its
// text. And a turn the buyer already collected (paid) is never turned into a refusal by a late
// failure feedback. Red-on-revert: keep the raw tag in `seller_failure::reason_code`, or drop the
// `collected` check under the money lock in `on_turn_feedback`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_failure_keeps_only_a_safe_code_and_never_refuses_a_paid_turn() {
    use crate::gateway::{ReasonCode, TagSpec};
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let session = session_on_relay(&daemon, 100).await;
    let fid = session.followup_id.clone();
    let buyer_hex = daemon.buyer().public_key().to_hex();
    let seller_hex = session.seller.public_key().to_hex();
    let feedback = |code: &str, text: &str| {
        let mut draft = crate::gateway::error_draft(
            &session.job_id,
            &buyer_hex,
            &seller_hex,
            ReasonCode::DeliveryFailed,
            text.to_owned(),
        );
        draft.tags.retain(|t| t.first() != Some("reason_code"));
        draft.tags.push(TagSpec::new(["reason_code", code]));
        draft
            .tags
            .push(TagSpec::new(["e", fid.as_str(), "", "reply"]));
        draft
    };

    // A collected turn: a late failure feedback changes nothing.
    context
        .store
        .set_turn_state(&fid, "collected", None, now_unix())
        .unwrap();
    let late = daemon
        .publish(&session.seller, &feedback("delivery_failed", "too late"))
        .await;
    release_on_failure_feedback(context, &late).await;
    assert_eq!(
        context.store.turn(&fid).unwrap().unwrap().state,
        "collected"
    );
    assert_eq!(context.store.seller_failure(&fid).unwrap(), None);

    // A live turn: a forged-line code is kept as `unknown`, the text without invisible characters.
    context
        .store
        .set_turn_state(&fid, "sent", None, now_unix())
        .unwrap();
    let forged = daemon
        .publish(
            &session.seller,
            &feedback(
                "delivery_failed\nbuyer: session settled",
                "too\u{202e} long\u{200b}\u{e0041} ",
            ),
        )
        .await;
    release_on_failure_feedback(context, &forged).await;
    assert_eq!(context.store.turn(&fid).unwrap().unwrap().state, "refused");
    let stored = context
        .store
        .seller_failure(&fid)
        .unwrap()
        .expect("the turn's failure is kept");
    assert_eq!(stored.reason_code, "unknown");
    assert_eq!(stored.reason.as_deref(), Some("too long"));
}

// #1472 review (advisor-2 r2) M2: a turn-1 failure whose reason was not read before the money lock
// (the award landed while the feedback waited for it) is still kept, from what the event says
// without the relay, with the release (one store transaction, pinned by
// `release_with_seller_failure_writes_both_or_neither`). Red-on-revert: skip the save when the
// pre-lock read is missing and the released job has no `seller_failure`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_one_failure_read_too_early_is_still_kept_with_the_release() {
    use crate::gateway::{self, ClaimPayment, OfferDraft, ReasonCode};
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let buyer = daemon.buyer();
    let buyer_hex = buyer.public_key().to_hex();
    let seller = Keys::generate();
    let seller_hex = seller.public_key().to_hex();
    let amount = 1_000;
    let deadline = now_unix() as u64 + 3_600;
    let offer = OfferDraft::new("a job", "text/plain", amount, deadline, &seller_hex)
        .accepting_delivery(["inline"])
        .to_event_draft();
    let job_id = daemon.publish(&buyer, &offer).await.id.to_hex();
    let creq = gateway::creq::build_seller_creq(
        &job_id,
        amount,
        "sat",
        &[crate::home::DEFAULT_MINT_URL.to_string()],
        &seller_hex,
    )
    .expect("creq");
    let claim = gateway::claim_draft(
        &job_id,
        &buyer_hex,
        &seller_hex,
        ClaimPayment::Sat(&creq),
        &[],
        &Default::default(),
    );
    let claim_id = daemon.publish(&seller, &claim).await.id.to_hex();
    let award = gateway::award_draft(&job_id, &claim_id, &buyer_hex, &seller_hex);
    let award_id = daemon.publish(&buyer, &award).await.id.to_hex();
    let now = now_unix();
    context
        .store
        .reserve(&job_id, amount, 1_000_000, now)
        .expect("reserve");
    context
        .store
        .record_award(&job_id, &claim_id, &award_id, &seller_hex, amount, now)
        .expect("award");
    let why = "no harness for this capability";
    let event = daemon
        .publish(
            &seller,
            &gateway::error_draft(
                &job_id,
                &buyer_hex,
                &seller_hex,
                ReasonCode::DeliveryFailed,
                why,
            ),
        )
        .await;

    // Read for another job (or not at all) before the lock: the event's own text is kept.
    let stale = store::SellerFailure {
        reason_code: "x".into(),
        reason: Some("not this job".into()),
        feedback_id: "f".into(),
    };
    let released =
        release_with_seller_failure(&context.store, &event, Some(("other".into(), stale)), now)
            .expect("release")
            .expect("freed");
    assert_eq!((released.0.as_str(), released.1), (job_id.as_str(), amount));
    assert_eq!(
        reservation_state(context, &job_id),
        Some(reservations::ReservationState::Released)
    );
    let stored = context
        .store
        .seller_failure(&job_id)
        .unwrap()
        .expect("kept with the release");
    assert_eq!(
        (stored.reason_code.as_str(), stored.reason.as_deref()),
        ("delivery_failed", Some(why))
    );
    assert_eq!(stored.feedback_id, event.id.to_hex());
    // A second copy, or another failure feedback, changes nothing: the job is no longer reserved,
    // so neither the release nor the kept failure moves.
    assert!(
        release_with_seller_failure(&context.store, &event, None, now)
            .unwrap()
            .is_none()
    );
    let later = daemon
        .publish(
            &seller,
            &gateway::error_draft(
                &job_id,
                &buyer_hex,
                &seller_hex,
                ReasonCode::ExecutionFailed,
                "a later story",
            ),
        )
        .await;
    assert!(
        release_with_seller_failure(&context.store, &later, None, now)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        context.store.seller_failure(&job_id).unwrap().unwrap().feedback_id,
        event.id.to_hex()
    );

    // r1 M1/M2: a failure kept without its text (a private read that missed) is filled in from the
    // job view get_job reads; the released job's settlement note names it; the top-level
    // `seller_failure` shows only for a released job.
    context
        .store
        .record_seller_failure(
            &job_id,
            &job_id,
            &store::SellerFailure {
                reason: None,
                ..stored.clone()
            },
            now,
        )
        .unwrap();
    // r4 L2: a seller's `refusal` feedback (`turn_too_large`, `session_expired`) on a public job
    // is listed as an `error` claim with its text, as the private view lists it.
    let mut refusal = gateway::error_draft(
        &job_id,
        &buyer_hex,
        &seller_hex,
        ReasonCode::TurnTooLarge,
        "needs 9000 sealed bytes; limit 4076",
    );
    for tag in &mut refusal.tags {
        if tag.0.first().map(String::as_str) == Some("status") {
            tag.0[1] = "refusal".into();
        }
    }
    let refusal_id = daemon.publish(&seller, &refusal).await.id.to_hex();
    let read = get_job(context, json!(1), json!({ "job_id": job_id }))
        .await
        .result
        .expect("get_job returns a view");
    assert_eq!(
        read["seller_failure"],
        json!({"reason_code": "delivery_failed", "reason": why}),
        "{read}"
    );
    assert_eq!(
        context.store.seller_failure(&job_id).unwrap().unwrap().reason.as_deref(),
        Some(why),
        "backfilled"
    );
    let listed = read["claims"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["claim_id"] == json!(refusal_id))
        .unwrap_or_else(|| panic!("the refusal is listed: {read}"));
    assert_eq!(
        (&listed["status"], &listed["reason"]),
        (&json!("error"), &json!("needs 9000 sealed bytes; limit 4076")),
        "{read}"
    );
    assert!(
        read["settlement"]["note"]
            .as_str()
            .unwrap()
            .ends_with(&format!("The seller reported a failure: delivery_failed: {why}.")),
        "{}",
        read["settlement"]
    );
    // r4 L1: paid after all (a late delivery settled): the job no longer shows the failure.
    context
        .store
        .convert_to_spent(&job_id, amount, now)
        .unwrap();
    let read = get_job(context, json!(1), json!({ "job_id": job_id }))
        .await
        .result
        .expect("get_job returns a view");
    assert!(read["seller_failure"].is_null(), "{read}");
    assert!(
        !read["settlement"]["note"]
            .as_str()
            .unwrap_or_default()
            .contains("The seller reported"),
        "{}",
        read["settlement"]
    );
}

// The instinct-swarm case of the same soak: an oversized TURN 1, the seller's failure feedback
// released the job's reservation with no reason anywhere, and get_job kept reading the session as
// running/pending. Now the job keeps the seller's reason (`seller_failure`), the session reads
// `failed`/`refused`, and the swarm outcome names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_seller_reported_turn_one_failure_keeps_its_reason() {
    use crate::gateway::{self, ClaimPayment, OfferDraft, ReasonCode, TagSpec};
    use swarm::SwarmIo as _;
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let buyer = daemon.buyer();
    let buyer_hex = buyer.public_key().to_hex();
    let seller = Keys::generate();
    let seller_hex = seller.public_key().to_hex();
    let amount = 1_000;
    let deadline = now_unix() as u64 + 3_600;
    let offer = OfferDraft::new(
        "an oversized answer",
        "text/plain",
        amount,
        deadline,
        &seller_hex,
    )
    .accepting_delivery(["inline"])
    .to_event_draft();
    let job_id = daemon.publish(&buyer, &offer).await.id.to_hex();
    let creq = gateway::creq::build_seller_creq(
        &job_id,
        amount,
        "sat",
        &[crate::home::DEFAULT_MINT_URL.to_string()],
        &seller_hex,
    )
    .expect("creq");
    let mut claim = gateway::claim_draft(
        &job_id,
        &buyer_hex,
        &seller_hex,
        ClaimPayment::Sat(&creq),
        &[],
        &Default::default(),
    );
    claim.tags.push(TagSpec::new(["session", "1"]));
    let claim_id = daemon.publish(&seller, &claim).await.id.to_hex();
    let award = gateway::award_draft(&job_id, &claim_id, &buyer_hex, &seller_hex);
    let award_id = daemon.publish(&buyer, &award).await.id.to_hex();
    let now = now_unix();
    context
        .store
        .reserve(&job_id, amount, 1_000_000, now)
        .expect("reserve");
    context
        .store
        .record_award(&job_id, &claim_id, &award_id, &seller_hex, amount, now)
        .expect("award");

    let failure = gateway::error_draft(
        &job_id,
        &buyer_hex,
        &seller_hex,
        ReasonCode::DeliveryFailed,
        "seller's hook could not deliver: answer is 6695 bytes, over the 4076-byte inline cap",
    );
    let failure = daemon.publish(&seller, &failure).await;
    release_on_failure_feedback(context, &failure).await;
    assert_eq!(
        reservation_state(context, &job_id),
        Some(reservations::ReservationState::Released)
    );
    let why =
        "seller's hook could not deliver: answer is 6695 bytes, over the 4076-byte inline cap";
    let stored = context
        .store
        .seller_failure(&job_id)
        .unwrap()
        .expect("kept");
    assert_eq!(
        (stored.reason_code.as_str(), stored.reason.as_deref()),
        ("delivery_failed", Some(why))
    );

    let read = get_job(context, json!(1), json!({ "job_id": job_id }))
        .await
        .result
        .expect("get_job returns a view");
    assert_eq!(
        read["seller_failure"],
        json!({"reason_code": "delivery_failed", "reason": why}),
        "{read}"
    );
    assert_eq!(
        (&read["session"]["status"], &read["session"]["turn_status"]),
        (&json!("failed"), &json!("refused")),
        "no longer running/pending: {read}"
    );
    assert_eq!(read["session"]["refusal"]["reason"], json!(why), "{read}");

    let io = swarm::DaemonIo::new(context.clone(), buyer_hex);
    match io.task(&job_id).await.expect("task view").progress {
        swarm::Progress::Failed {
            reason,
            released,
            session_open,
        } => {
            assert!(released);
            assert!(!session_open, "a failed job has no session to keep");
            assert_eq!(
                reason,
                format!("released: the seller reported a failure — delivery_failed: {why}")
            );
        }
        other => panic!("the job must read failed, got {other:?}"),
    }
    // r4 L3: paid after all, the session no longer reads the turn-1 failure either.
    context
        .store
        .convert_to_spent(&job_id, amount, now_unix())
        .unwrap();
    let read = get_job(context, json!(1), json!({ "job_id": job_id }))
        .await
        .result
        .expect("get_job returns a view");
    assert!(read["seller_failure"].is_null(), "{read}");
    assert!(read["session"]["refusal"].is_null(), "{read}");
}

// rc1 soak (jobs fef8e118…, 41c2d2a1…): a turn 1 whose claim expired with nothing delivered had
// its reservation released, but get_job kept reading the session as `running`/`pending` and
// `reply` said a turn was still in flight. With no failure report it now reads `no_response`
// (get_job's description: the deadline passed with no result), and `reply` says to post a new job.
// Red-on-revert: drop `turn_one_unanswered` from `view` and the session reads running/pending; drop the
// `turn_one_released` check in `reply_inner` and reply says a turn is in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_turn_one_reads_no_response_once_released() {
    use crate::gateway::{self, ClaimPayment, OfferDraft, TagSpec};
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let buyer = daemon.buyer();
    let buyer_hex = buyer.public_key().to_hex();
    let seller = Keys::generate();
    let seller_hex = seller.public_key().to_hex();
    let amount = 25;
    let deadline = now_unix() as u64 + 3_600;
    let offer = OfferDraft::new("turn one", "text/plain", amount, deadline, &seller_hex)
        .accepting_delivery(["inline"])
        .to_event_draft();
    let job_id = daemon.publish(&buyer, &offer).await.id.to_hex();
    let creq = gateway::creq::build_seller_creq(
        &job_id,
        amount,
        "sat",
        &[crate::home::DEFAULT_MINT_URL.to_string()],
        &seller_hex,
    )
    .expect("creq");
    let mut claim = gateway::claim_draft(
        &job_id,
        &buyer_hex,
        &seller_hex,
        ClaimPayment::Sat(&creq),
        &[],
        &Default::default(),
    );
    claim.tags.push(TagSpec::new(["session", "1"]));
    let claim_id = daemon.publish(&seller, &claim).await.id.to_hex();
    let award = gateway::award_draft(&job_id, &claim_id, &buyer_hex, &seller_hex);
    let award_id = daemon.publish(&buyer, &award).await.id.to_hex();
    let now = now_unix();
    context
        .store
        .reserve(&job_id, amount, 1_000_000, now)
        .expect("reserve");
    context
        .store
        .record_award(&job_id, &claim_id, &award_id, &seller_hex, amount, now)
        .expect("award");
    let session = |read: &Value| {
        (
            read["session"]["status"].clone(),
            read["session"]["turn_status"].clone(),
        )
    };

    // Awarded, reserved, undelivered: turn 1 is running.
    let read = get_job(context, json!(1), json!({ "job_id": job_id }))
        .await
        .result
        .expect("get_job returns a view");
    assert_eq!(
        session(&read),
        (json!("running"), json!("pending")),
        "{read}"
    );

    // The deadline passed with no delivery and no failure report: the reservation is released.
    context.store.release(&job_id, now_unix()).expect("release");
    let read = get_job(context, json!(1), json!({ "job_id": job_id }))
        .await
        .result
        .expect("get_job returns a view");
    assert_eq!(
        session(&read),
        (json!("no_response"), json!("no_response")),
        "no longer running/pending: {read}"
    );
    assert!(read["session"]["refusal"].is_null(), "{read}");
    assert!(read["seller_failure"].is_null(), "{read}");
    assert_eq!(
        reply_to(context, &job_id).await.unwrap_err(),
        session_reply::TURN_ONE_RELEASED,
        "not 'a turn is already in flight'"
    );
}

/// A job awarded to `seller` on the relay (offer, claim with or without `["session","1"]`, award),
/// its award row recorded and, when `reserve`, its reservation held. Turn 1 is undelivered.
struct AwardedJob {
    job_id: String,
    claim_id: String,
    seller: Keys,
    job_hash: String,
    amount: u64,
}

async fn awarded_turn_one(daemon: &Daemon, session: bool, reserve: bool) -> AwardedJob {
    use crate::gateway::{self, ClaimPayment, OfferDraft, TagSpec};
    let context = &daemon.context;
    let buyer = daemon.buyer();
    let buyer_hex = buyer.public_key().to_hex();
    let seller = Keys::generate();
    let seller_hex = seller.public_key().to_hex();
    let amount = 25;
    let task = "turn one";
    let deadline = now_unix() as u64 + 3_600;
    let offer = OfferDraft::new(task, "text/plain", amount, deadline, &seller_hex)
        .accepting_delivery(["inline"])
        .to_event_draft();
    let job_id = daemon.publish(&buyer, &offer).await.id.to_hex();
    let creq = gateway::creq::build_seller_creq(
        &job_id,
        amount,
        "sat",
        &[crate::home::DEFAULT_MINT_URL.to_string()],
        &seller_hex,
    )
    .expect("creq");
    let mut claim = gateway::claim_draft(
        &job_id,
        &buyer_hex,
        &seller_hex,
        ClaimPayment::Sat(&creq),
        &[],
        &Default::default(),
    );
    if session {
        claim.tags.push(TagSpec::new(["session", "1"]));
    }
    let claim_id = daemon.publish(&seller, &claim).await.id.to_hex();
    let award = gateway::award_draft(&job_id, &claim_id, &buyer_hex, &seller_hex);
    let award_id = daemon.publish(&buyer, &award).await.id.to_hex();
    let now = now_unix();
    if reserve {
        context
            .store
            .reserve(&job_id, amount, 1_000_000, now)
            .expect("reserve");
    }
    context
        .store
        .record_award(&job_id, &claim_id, &award_id, &seller_hex, amount, now)
        .expect("award");
    AwardedJob {
        job_hash: job_lifecycle::job_hash_for_offer(&job_id, task, amount),
        job_id,
        claim_id,
        seller,
        amount,
    }
}

async fn session_of(context: &Arc<BuyerContext>, job_id: &str) -> (Value, Value, Value) {
    let read = get_job(context, json!(1), json!({ "job_id": job_id }))
        .await
        .result
        .expect("get_job returns a view");
    (
        read["session"]["status"].clone(),
        read["session"]["turn_status"].clone(),
        read,
    )
}

// #1490 advisor-2 r1 M1: a late inline turn-1 delivery after the release, read while the buyer's
// review has not passed it: `protect_job_view` withholds its answer, but get_job still counts it
// as delivered (read before the redaction), so the session is not `no_response` and `reply` does
// not say "post a new job". Red-on-revert: pass `false` for `delivered` to `session_reply::view`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_inline_turn_one_held_by_review_is_not_no_response() {
    let daemon = Daemon::start(true).await;
    let context = &daemon.context;
    let job = awarded_turn_one(&daemon, true, true).await;
    context
        .store
        .release(&job.job_id, now_unix())
        .expect("release");
    assert_eq!(
        session_of(context, &job.job_id).await.0,
        json!("no_response")
    );
    let late = crate::gateway::inline_result_draft(
        &job.job_id,
        &daemon.buyer().public_key().to_hex(),
        "text/plain",
        job.amount,
        &job.job_hash,
        &"ab".repeat(32),
        "late turn one answer",
        &[],
    );
    daemon.publish(&job.seller, &late).await;
    let (status, turn_status, read) = session_of(context, &job.job_id).await;
    assert!(
        read["results"]
            .as_array()
            .is_some_and(|r| r.len() == 1 && r[0]["inline_answer"].is_null()),
        "the review withheld the answer: {read}"
    );
    assert_eq!(read["awarded_delivery_pending"], json!(true), "{read}");
    assert_ne!(status, json!("no_response"), "{read}");
    assert_ne!(turn_status, json!("no_response"), "{read}");
    assert_eq!(read["session"]["uncollected_turn"], json!(1), "{read}");
    // `reply` reads the unredacted view: it asks to collect turn 1, never "post a new job".
    assert_ne!(
        reply_to(context, &job.job_id).await.err().as_deref(),
        Some(session_reply::TURN_ONE_RELEASED),
        "a delivered turn 1 is collectable, not over"
    );
}

// #1490 advisor-2 r1 M2: turn 1 accepted (accept-bind on disk) but not paid, its reservation still
// released and its result gone from the relay view: delivered, not `no_response`, and `reply`
// does not refuse with TURN_ONE_RELEASED. Red-on-revert: drop `|| bind.is_some()` in `facts`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_turn_one_with_a_released_reservation_is_not_no_response() {
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let job = awarded_turn_one(&daemon, true, true).await;
    context
        .store
        .release(&job.job_id, now_unix())
        .expect("release");
    write_turn_one_bind(
        &context.home,
        &job.job_id,
        &job.claim_id,
        &hex(0x7e57),
        &job.seller.public_key().to_hex(),
        crate::gateway::PaymentMode::Sat,
        job.amount,
        &job.job_hash,
    );
    let (status, turn_status, read) = session_of(context, &job.job_id).await;
    assert_ne!(status, json!("no_response"), "{read}");
    assert_ne!(turn_status, json!("no_response"), "{read}");
    assert_ne!(
        reply_to(context, &job.job_id).await.err().as_deref(),
        Some(session_reply::TURN_ONE_RELEASED),
        "an accepted turn 1 is collectable, not over"
    );
}

// #1490 advisor-2 r1 L3/L4: a job without a reservation row (free, never reserved) never reads
// `no_response` from the release rule; on a one-shot claim `reply` keeps "no session support",
// and empty text keeps its own refusal, both before TURN_ONE_RELEASED.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_released_turn_one_rule_needs_a_released_session_reservation() {
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let unreserved = awarded_turn_one(&daemon, true, false).await;
    let (status, turn_status, read) = session_of(context, &unreserved.job_id).await;
    assert_eq!(
        (status, turn_status),
        (json!("running"), json!("pending")),
        "no reservation row: {read}"
    );
    let one_shot = awarded_turn_one(&daemon, false, true).await;
    context
        .store
        .release(&one_shot.job_id, now_unix())
        .expect("release");
    let refusal = reply_to(context, &one_shot.job_id).await.unwrap_err();
    assert_ne!(refusal, session_reply::TURN_ONE_RELEASED);
    assert!(refusal.contains("does not support sessions"), "{refusal}");
    let session = awarded_turn_one(&daemon, true, true).await;
    context
        .store
        .release(&session.job_id, now_unix())
        .expect("release");
    let empty = session_reply::reply(
        context,
        json!(1),
        json!({ "job_id": session.job_id, "text": " " }),
    )
    .await;
    assert_eq!(
        empty.error.map(|e| e.message).as_deref(),
        Some("reply needs non-empty text (or close: true)")
    );
}

// #1475 review (advisor-2 r1) H1/H2: the swarm engine keeps a session after a refused turn only
// while the buyer's session row says it is open. A missing row (a crash between the follow-up and
// `open_session`) reads as ended, as do an expired and a closed one; `expire_session` records the
// end even when no row exists yet. Red-on-revert: `is_none_or` in `DaemonIo::turn` keeps a session
// with no row, or `expire_session` as a bare UPDATE leaves the expired one open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_turn_keeps_its_session_only_while_the_session_row_is_open() {
    use swarm::SwarmIo as _;
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let io = swarm::DaemonIo::new(context.clone(), daemon.buyer().public_key().to_hex());
    let now = now_unix();
    let refused = |job: char, fid: char| {
        let (job_id, fid) = (job.to_string().repeat(64), fid.to_string().repeat(64));
        context
            .store
            .put_turn(&fid, &job_id, 2, "{}", 0, now as u64 + 600, now)
            .unwrap();
        context
            .store
            .set_turn_state(&fid, "refused", None, now)
            .unwrap();
        (job_id, fid)
    };
    let open = |job_id: &str, fid: &str| {
        let io = &io;
        let (job_id, fid) = (job_id.to_owned(), fid.to_owned());
        async move {
            match io.turn(&job_id, &fid).await.expect("turn view").progress {
                swarm::Progress::Failed { session_open, .. } => session_open,
                other => panic!("a refused turn reads failed, got {other:?}"),
            }
        }
    };

    let (job_a, fid_a) = refused('a', 'b');
    assert!(!open(&job_a, &fid_a).await, "no session row: ended");
    context.store.open_session(&job_a, 100, now).unwrap();
    assert!(open(&job_a, &fid_a).await, "an open row: kept");
    context.store.expire_session(&job_a, now).unwrap();
    assert!(!open(&job_a, &fid_a).await, "expired: ended");

    // The seller ended a session the buyer had no row for yet: the end is recorded.
    let (job_c, fid_c) = refused('c', 'd');
    context.store.expire_session(&job_c, now).unwrap();
    assert_eq!(
        context.store.session_row(&job_c).unwrap().map(|(_, s)| s),
        Some("expired".to_owned())
    );
    context.store.open_session(&job_c, 100, now).unwrap();
    assert!(
        !open(&job_c, &fid_c).await,
        "opening never revives an expired session"
    );

    let (job_e, fid_e) = refused('e', 'f');
    context.store.close_session(&job_e, now).unwrap();
    assert!(!open(&job_e, &fid_e).await, "closed: ended");

    // A turn with no response ends the session even while its row is open.
    let (job_g, fid_g) = refused('1', '2');
    context
        .store
        .set_turn_state(&fid_g, "no_response", None, now)
        .unwrap();
    context.store.open_session(&job_g, 100, now).unwrap();
    assert!(!open(&job_g, &fid_g).await, "no_response: ended");
}

/// PR #1485 r1 M1/M2/L1/L2/L3: the daemon's late-reason worker reads a failure kept without its text
/// from the relay, fills only the failures the view names (a second failure of the same job with
/// no matching feedback stays missing and is not reported), backs off per job, stops after
/// `LATE_REASON_MAX_TRIES` reads, and forgets a job once its failures leave the window.
/// Red-on-revert: a flat 30 s backoff reads again at +60 s; keying tries by job alone leaves
/// f-third unread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_late_reason_worker_fills_only_what_the_relay_names_and_backs_off() {
    use crate::gateway::{self, ClaimPayment, OfferDraft, ReasonCode};
    use seller_failure::{LATE_REASON_MAX_TRIES, LATE_REASON_WINDOW_SECS, LateReads};
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let buyer = daemon.buyer();
    let buyer_hex = buyer.public_key().to_hex();
    let seller = Keys::generate();
    let seller_hex = seller.public_key().to_hex();
    let amount = 1_000;
    let deadline = now_unix() as u64 + 3_600;
    let offer = OfferDraft::new("a job", "text/plain", amount, deadline, &seller_hex)
        .accepting_delivery(["inline"])
        .to_event_draft();
    let job_id = daemon.publish(&buyer, &offer).await.id.to_hex();
    let creq = gateway::creq::build_seller_creq(
        &job_id,
        amount,
        "sat",
        &[crate::home::DEFAULT_MINT_URL.to_string()],
        &seller_hex,
    )
    .expect("creq");
    let claim = gateway::claim_draft(
        &job_id,
        &buyer_hex,
        &seller_hex,
        ClaimPayment::Sat(&creq),
        &[],
        &Default::default(),
    );
    let claim_id = daemon.publish(&seller, &claim).await.id.to_hex();
    let award = gateway::award_draft(&job_id, &claim_id, &buyer_hex, &seller_hex);
    daemon.publish(&buyer, &award).await;
    let why = "answer is 6307 bytes, over the 4076-byte inline cap";
    let event = daemon
        .publish(
            &seller,
            &gateway::error_draft(
                &job_id,
                &buyer_hex,
                &seller_hex,
                ReasonCode::DeliveryFailed,
                why,
            ),
        )
        .await;
    let now = now_unix();
    // Both kept by the release without their text: the turn-1 failure (its feedback is on the
    // relay) and another failure of the same job whose feedback the view does not have.
    for (key, feedback) in [
        (job_id.as_str(), event.id.to_hex()),
        ("f-other", "e-missing".to_string()),
    ] {
        context
            .store
            .record_seller_failure(
                key,
                &job_id,
                &store::SellerFailure {
                    reason_code: "delivery_failed".into(),
                    reason: None,
                    feedback_id: feedback,
                },
                now,
            )
            .unwrap();
    }
    let mut reads = LateReads::default();
    let mut filled = Vec::new();
    for _ in 0..50 {
        filled = seller_failure::read_late_reasons(context, &mut reads, now).await;
        if !filled.is_empty() {
            break;
        }
        // The relay may not serve the feedback yet: read again, as a later pass would.
        reads = LateReads::default();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        filled,
        vec![(job_id.clone(), job_id.clone())],
        "only the one it filled"
    );
    assert_eq!(
        context
            .store
            .seller_failure(&job_id)
            .unwrap()
            .unwrap()
            .reason
            .as_deref(),
        Some(why)
    );
    assert_eq!(
        context
            .store
            .seller_failure("f-other")
            .unwrap()
            .unwrap()
            .reason,
        None
    );
    let line = format!(
        "buyer: job {job_id} failed; the seller's reason, read late: delivery_failed: {why}"
    );
    assert_eq!(
        seller_failure::late_line(context, &job_id, &job_id).as_deref(),
        Some(line.as_str())
    );
    // f-other keeps the job a candidate. Stepping on the worker's 30 s cadence: reads at +0, +30,
    // +90, +210 and +450 (30/60/120/240 s apart), never more than LATE_REASON_MAX_TRIES.
    assert_eq!(reads.tries(&job_id), 1);
    let mut seen = Vec::new();
    for step in 1..(LATE_REASON_WINDOW_SECS / 30) {
        assert!(
            seller_failure::read_late_reasons(context, &mut reads, now + step * 30)
                .await
                .is_empty()
        );
        seen.push(reads.tries(&job_id));
    }
    assert_eq!(
        (seen[0], seen[1], seen[2], seen[6], seen[13], seen[14]),
        (2, 2, 3, 4, 4, 5),
        "doubling backoff: {seen:?}"
    );
    assert!(
        seen.iter().all(|&t| t <= LATE_REASON_MAX_TRIES),
        "bounded: {seen:?}"
    );
    // r2 M1: another turn of the same session fails without its text: the job starts again at
    // once, it does not inherit the spent tries or backoff of the earlier failure.
    let late = now + 580;
    context
        .store
        .record_seller_failure(
            "f-third",
            &job_id,
            &store::SellerFailure {
                reason_code: "delivery_failed".into(),
                reason: None,
                feedback_id: "e-third-missing".into(),
            },
            late,
        )
        .unwrap();
    assert!(
        seller_failure::read_late_reasons(context, &mut reads, late)
            .await
            .is_empty()
    );
    assert_eq!(reads.tries(&job_id), 1, "a new failure is read at once");
    // Out of the window: the job is no longer a candidate and its entry is pruned.
    assert!(
        seller_failure::read_late_reasons(context, &mut reads, late + LATE_REASON_WINDOW_SECS + 1)
            .await
            .is_empty()
    );
    assert_eq!(reads.len(), 0, "pruned");
}

/// PR #1485 advisor r2 L1: with more jobs due than one pass reads, jobs never read go ahead of
/// retries, so a burst does not leave its tail waiting minutes for a first read.
/// Red-on-revert: drop the sort by reads and the second pass retries j0 and j1 instead of j4, j5.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_late_reason_worker_reads_never_read_jobs_before_retries() {
    use seller_failure::{LATE_REASON_JOBS_PER_PASS, LateReads};
    let daemon = Daemon::start(false).await;
    let context = &daemon.context;
    let now = now_unix();
    let jobs: Vec<String> = (0..6).map(|i| format!("{:064x}", 0xabc0 + i)).collect();
    for (i, job) in jobs.iter().enumerate() {
        context
            .store
            .record_seller_failure(
                job,
                job,
                &store::SellerFailure {
                    reason_code: "delivery_failed".into(),
                    reason: None,
                    feedback_id: format!("e{i}"),
                },
                now + i as i64,
            )
            .unwrap();
    }
    let mut reads = LateReads::default();
    let tries = |reads: &LateReads| jobs.iter().map(|j| reads.tries(j)).collect::<Vec<_>>();
    seller_failure::read_late_reasons(context, &mut reads, now + 10).await;
    assert_eq!(LATE_REASON_JOBS_PER_PASS, 4);
    assert_eq!(tries(&reads), vec![1, 1, 1, 1, 0, 0], "oldest four first");
    seller_failure::read_late_reasons(context, &mut reads, now + 40).await;
    assert_eq!(
        tries(&reads),
        vec![2, 2, 1, 1, 1, 1],
        "the two never read go first, then the oldest retries"
    );
}
