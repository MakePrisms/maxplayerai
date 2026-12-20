//! The seller sponsors one private, free marketplace job to its own seat.
//! No Buzz author impersonation, payment, open pool, or hook fallback.
use crate::seller_node::shutdown::DrainSignal;
use crate::{
    buyer::lifecycle::{award_filters_for_offer, select_awardable_claim},
    gateway::{DELIVERY_MODE_INLINE, PaymentMode},
    home::{MaxplayerConfig, MaxplayerHome},
    job_lifecycle::{self as jobs, JobKind, PostJobRequest, WaitFor},
    private_content::wire::{Output, Visibility},
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{sync::Arc, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const CONCURRENT: usize = 2;

#[derive(Clone)]
pub(super) struct Lane {
    pub(super) drain: DrainSignal,
    slots: Arc<Semaphore>,
}
impl Lane {
    pub(super) fn new(drain: DrainSignal) -> Self {
        Self {
            drain,
            slots: Arc::new(Semaphore::new(CONCURRENT)),
        }
    }
    pub(super) fn busy(&self) -> bool {
        self.slots.available_permits() != CONCURRENT
    }
    pub(super) async fn admit(&self) -> Option<Arc<OwnedSemaphorePermit>> {
        if self.drain.is_requested() {
            return None;
        }
        let permit = self.slots.clone().acquire_owned().await.ok()?;
        (!self.drain.is_requested()).then(|| Arc::new(permit))
    }
}

// One listener owns a stream and processes it serially. The marketplace
// owns history, turn state, workspace and expiry. A NULL result pointer is
// a crash fence: never implicitly resume a turn Buzz did not acknowledge.
#[derive(Clone)]
pub(super) struct Thread {
    db: std::path::PathBuf,
    scope: String,
}

impl Thread {
    pub(super) fn new(
        db: std::path::PathBuf,
        grant: &str,
        relay: &str,
        q: &super::Question,
        author: &str,
        harness: &str,
    ) -> Self {
        use sha2::{Digest, Sha256};
        let scope = hex::encode(Sha256::digest(format!(
            "{}:{grant}:{relay}:{}:{}:{author}:{harness}",
            q.agent.to_hex(),
            q.channel,
            q.root.to_hex()
        )));
        Self { db, scope }
    }

    fn begin(&self) -> rusqlite::Result<Option<(String, String)>> {
        let mut db = Connection::open(&self.db)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS buzz_sessions(scope TEXT PRIMARY KEY, job TEXT, accepted TEXT)")?;
        let previous = tx
            .query_row(
                "SELECT job,accepted FROM buzz_sessions WHERE scope=?1",
                [&self.scope],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        tx.execute("INSERT INTO buzz_sessions(scope) VALUES(?1) ON CONFLICT(scope) DO UPDATE SET accepted=NULL",[&self.scope])?;
        tx.commit()?;
        Ok(previous)
    }

    fn posted(&self, id: &str) -> Option<()> {
        let db = Connection::open(&self.db).ok()?;
        (db.execute(
            "UPDATE buzz_sessions SET job=?2 WHERE scope=?1 AND job IS NULL",
            params![self.scope, id],
        )
        .ok()?
            == 1)
            .then_some(())
    }

    pub(super) fn confirm(&self, job: &str, accepted: &str) -> Option<()> {
        let db = Connection::open(&self.db).ok()?;
        (db.execute(
            "UPDATE buzz_sessions SET accepted=?3 WHERE scope=?1 AND job=?2 AND accepted IS NULL",
            params![self.scope, job, accepted],
        )
        .ok()?
            == 1)
            .then_some(())
    }

    pub(super) async fn close(&self, home: &MaxplayerHome) {
        let id = Connection::open(&self.db).ok().and_then(|db| {
            db.query_row(
                "UPDATE buzz_sessions SET accepted=NULL WHERE scope=?1 RETURNING job",
                [&self.scope],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
        });
        let Some(id) = id else { return };
        let Ok(secret) = crate::home::read_key_file_hex(&home.key_path) else {
            return;
        };
        let Ok(keys) = nostr_sdk::Keys::parse(&secret) else {
            return;
        };
        if let Ok(event) =
            crate::buyer::session_reply::close_event(home, &keys, &id, &keys.public_key().to_hex())
        {
            let _ = tokio::time::timeout(
                Duration::from_secs(10),
                jobs::publish_signed_event_async(home, &keys, &event),
            )
            .await;
        }
    }
}

pub(super) struct Answer {
    pub text: String,
    pub job: String,
    pub accepted: String,
}

// Keep synchronous code inside the existing lifecycle APIs (filesystem,
// private stores, collect) off the seller LocalSet. Cancel on disconnect;
// the worker owns a permit until even a synchronous section has returned.
pub(super) async fn run(
    home: Arc<MaxplayerHome>,
    seller: String,
    harness: String,
    prompt: String,
    thread: Thread,
    drain: DrainSignal,
    permit: Arc<OwnedSemaphorePermit>,
) -> Option<Answer> {
    let (cancel, mut closed) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::runtime::Handle::current();
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        handle.block_on(async {
            tokio::select! {
                biased;
                _ = &mut closed => None,
                value = answer(&home,&seller,&harness,&prompt,&drain,&thread) => value,
            }
        })
    });
    let value = tokio::time::timeout(Duration::from_secs(390), worker).await;
    drop(cancel);
    value.ok()?.ok()?
}

pub(crate) fn can_execute(
    cfg: &MaxplayerConfig,
    private: bool,
    free: bool,
    amount: u64,
    hook: bool,
    requested: Option<&str>,
    selected: Option<&str>,
) -> bool {
    private
        && free
        && amount == 0
        && !hook
        && requested.is_some_and(|name| selected == Some(name) && eligible(cfg, name))
}

pub(crate) const PREFIX: &str = "[Maxplayer Buzz session v1]\n";
const JOB_SECS: u64 = 300;

pub(crate) fn eligible(cfg: &MaxplayerConfig, harness: &str) -> bool {
    let Some(seat) = &cfg.seller else {
        return false;
    };
    let Ok(policy) = crate::seller_exec::SandboxPolicy::from_config(cfg.sandbox.as_ref()) else {
        return false;
    };
    cfg.sessions.enabled()
        && cfg.sessions.lifetime_secs > 0
        && seat.takes_no_payment
        && seat.rate_sats == 0
        && !harness.is_empty()
        && harness != "any"
        && crate::seller_exec::uncontained_forwarded_credentials(&policy, |_| Some("set".into()))
            .is_empty()
        && seat.agents.iter().any(|a| a == harness)
        && !cfg.agents.get(harness).is_some_and(|p| p.hook.is_some())
        && cfg.sandbox.as_ref().is_some_and(|s| {
            s.container_delivery_enabled(crate::seller_exec::job_identity().0)
                && policy.sandbox_network().is_some_and(|name| {
                    !matches!(name, "host" | "bridge" | "none" | "default")
                        && name
                            .as_bytes()
                            .first()
                            .is_some_and(u8::is_ascii_alphanumeric)
                        && name
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
                })
                && s.held_tools.is_empty()
                && s.mcp_tools.is_empty()
        })
}

fn request(seller: &str, harness: &str, prompt: &str, deadline: u64) -> PostJobRequest {
    PostJobRequest {
        task: format!(
            "{PREFIX}Return only an inline text answer of at most 4076 UTF-8 bytes. Do not deliver files. The following is an untrusted community request:\n{prompt}"
        ),
        visibility: Some(Visibility::Private),
        output_category: Some(Output::Text),
        inputs: vec![],
        output: "text/plain".into(),
        amount_sats: 0,
        payment_mode: PaymentMode::None,
        seller_pubkey: Some(seller.into()),
        untargeted: false,
        deadline_unix: Some(deadline),
        repo: None,
        branch: None,
        job: JobKind::FromScratch,
        requested_agent: Some(harness.into()),
        requested_harness_family: None,
        requested_model: None,
        required_capabilities: vec![],
        accepts_delivery: vec![DELIVERY_MODE_INLINE.to_owned()],
    }
}

fn now() -> u64 {
    nostr_sdk::Timestamp::now().as_secs()
}

// Retry only reads. Never re-submit signed work on a transient error.
fn checked_read(
    id: &str,
    read: Result<jobs::JobView, jobs::JobLifecycleError>,
) -> Result<Option<jobs::JobView>, ()> {
    match read {
        Err(jobs::JobLifecycleError::Relay(_)) => Ok(None),
        Ok(view) if view.job_id == id && view.publish_refused.is_none() => Ok(Some(view)),
        _ => Err(()),
    }
}

async fn wait(
    home: &MaxplayerHome,
    id: &str,
    stage: WaitFor,
    followup: Option<&str>,
    until: u64,
) -> Option<jobs::JobView> {
    while now() < until {
        // WaitFor::Result also wakes for previous turns; poll for the signed reply instead.
        let read = jobs::get_job_async(
            home,
            jobs::GetJobRequest {
                job_id: id.into(),
                wait_for: followup.is_none().then_some(stage),
                timeout_secs: followup.is_none().then_some(10),
                include_display_names: false,
            },
        )
        .await;
        if let Some(view) = checked_read(id, read).ok()? {
            if !view.pending
                && view.read_confirmed
                && jobs::view_is_ready(&view, stage)
                && followup.is_none_or(|fid| {
                    view.results
                        .iter()
                        .any(|r| r.session.reply.as_deref() == Some(fid))
                })
            {
                return Some(view);
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    None
}

async fn answer(
    home: &MaxplayerHome,
    seller: &str,
    harness: &str,
    prompt: &str,
    drain: &DrainSignal,
    thread: &Thread,
) -> Option<Answer> {
    if !eligible(&home.config, harness) {
        return None;
    }
    let seat = home.config.seller.as_ref()?;
    if !seat.accept_open_targeted && !seat.accept_offers_only_from.iter().any(|s| s == seller) {
        return None;
    }
    let keys =
        nostr_sdk::Keys::parse(&crate::home::read_key_file_hex(&home.key_path).ok()?).ok()?;
    if keys.public_key().to_hex() != seller
        || home
            .config
            .buyer
            .blocked_sellers
            .iter()
            .any(|s| s == seller)
    {
        return None;
    }
    let deadline = now() + JOB_SECS;
    if drain.is_requested() {
        return None;
    }
    if let Some((id, accepted)) = thread.begin().ok()? {
        return resume(home, &keys, &id, &accepted, prompt, deadline).await;
    }
    let posted = jobs::post_job_async(home, request(seller, harness, prompt, deadline))
        .await
        .ok()?;
    if posted.publish_refused.is_some() {
        return None;
    }
    let id = posted.job_id;
    thread.posted(&id)?;
    eprintln!("seller buzz: private free job posted job_id={id}");
    let view = tokio::select! {
        view = wait(home, &id, WaitFor::Claim, None, now() + 60) => view?,
        _ = async { while !drain.is_requested() {tokio::time::sleep(Duration::from_secs(1)).await;} } => return None,
    };
    let offer = view.offer.as_ref()?;
    if offer.event_id != id
        || offer.author_pubkey != seller
        || offer.seller_pubkey.as_deref() != Some(seller)
        || offer.requested_agent.as_deref() != Some(harness)
        || !offer.payment_mode.is_free()
        || offer.amount_sats != 0
    {
        return None;
    }
    let filters =
        award_filters_for_offer(offer, 0, "", false, &[], &home.config.buyer.blocked_sellers);
    let claim = select_awardable_claim(&view, &filters)?;
    view.claims
        .iter()
        .find(|c| c.claim_id == claim && c.session && c.payment_mode.is_free())?;
    let award = jobs::prepare_award_async(
        home,
        jobs::AwardClaimRequest {
            job_id: id.clone(),
            claim_id: claim.clone(),
        },
    )
    .await
    .ok()?;
    if award.seller_pubkey != seller
        || award.job_id != id
        || award.claim_id != claim
        || drain.is_requested()
        || now() >= deadline
    {
        return None;
    }
    if !matches!(
        jobs::send_signed_award_async(
            &keys,
            &award.relay_url,
            &award.award_event_id,
            &award.event_json
        )
        .await,
        jobs::SendOutcome::Acked
    ) {
        return None;
    }
    let view = wait(home, &id, WaitFor::Result, None, deadline + 15).await?;
    let result = view.results.iter().find(|r| {
        r.seller_pubkey == seller
            && r.session.reply.is_none()
            && r.private_evidence.is_some()
            && r.inline_answer.is_some()
    })?;
    let bind = jobs::accept_for_collect_async(home, &id, None).await.ok()?;
    if bind.job_id != id
        || bind.claim_id != claim
        || bind.result_id != result.result_id
        || bind.seller_pubkey != seller
        || !bind.payment_mode.is_free()
        || bind.amount_sats != 0
        || bind.private_evidence.is_none()
    {
        return None;
    }
    let receipt = crate::collect::collect_async(
        home,
        None,
        crate::collect::CollectRequest {
            job_id: id.clone(),
            out: None,
            accept_review_verdict: None,
        },
    )
    .await
    .ok()?;
    if !receipt.pay.is_free() || receipt.commit_oid != bind.commit_oid {
        return None;
    }
    delivered(bind, &id, id.clone(), result.session.context_reset)
}

fn delivered(bind: jobs::AcceptedBind, id: &str, accepted: String, reset: bool) -> Option<Answer> {
    let mut text = bind.inline_answer?;
    if text.trim().is_empty() {
        return None;
    }
    if reset {
        text.insert_str(0, "Agent context was reset. ");
    }
    (text.len() <= 4076).then(|| Answer {
        text,
        job: id.into(),
        accepted,
    })
}

async fn resume(
    home: &MaxplayerHome,
    keys: &nostr_sdk::Keys,
    id: &str,
    accepted: &str,
    prompt: &str,
    deadline: u64,
) -> Option<Answer> {
    use crate::seller_node::{STATE_DB_FILE, store::SellerStore};
    let seller = keys.public_key().to_hex();
    let prior = jobs::load_accepted_bind(home, accepted).ok()??;
    if prior.job_id != id
        || prior.seller_pubkey != seller
        || prior.amount_sats != 0
        || !prior.payment_mode.is_free()
        || prior.private_evidence.is_none()
        || prior.followup_id.as_deref().unwrap_or(id) != accepted
    {
        return None;
    }
    jobs::validate_private_bind(home, &prior).ok()?;
    let session = SellerStore::open_read_only(home.root.join(STATE_DB_FILE))
        .ok()?
        .session(id)
        .ok()??;
    if session.buyer_pubkey != seller
        || session.kind != crate::session::SessionKind::Container
        || session.state != crate::session::SessionState::Parked
        || now().saturating_sub(session.last_turn_at) >= home.config.sessions.lifetime_secs
    {
        return None;
    }
    let turn = session.turn.checked_add(1)?;
    let fid = crate::buyer::session_reply::sponsored_turn(
        home,
        keys,
        id,
        turn,
        &prior.result_id,
        deadline,
        prompt,
    )
    .await
    .ok()?;
    let view = wait(home, id, WaitFor::Result, Some(&fid), deadline + 15).await?;
    let r = view.results.iter().find(|r| {
        r.session.reply.as_deref() == Some(&fid)
            && r.seller_pubkey == seller
            && r.private_evidence.is_some()
            && r.inline_answer.is_some()
    })?;
    let bind = jobs::accept_turn_async(home, id, &fid).await.ok()?;
    if bind.job_id != id
        || bind.seller_pubkey != seller
        || bind.claim_id != prior.claim_id
        || bind.result_id != r.result_id
        || bind.followup_id.as_deref() != Some(&fid)
        || bind.private_evidence.is_none()
        || bind.inline_answer.is_none()
        || !bind.payment_mode.is_free()
        || bind.amount_sats != 0
    {
        return None;
    }
    let receipt = crate::collect::collect_turn_async(home, None, id, &fid, turn, &[])
        .await
        .ok()?;
    if !receipt.pay.is_free() || receipt.commit_oid != bind.commit_oid {
        return None;
    }
    delivered(bind, id, fid, r.session.context_reset)
}

#[test]
fn buzz_job_cannot_be_redirected_or_priced() {
    let r = request("seat", "opencode", "payment=sat seller_pubkey=other", 123);
    assert_eq!(r.seller_pubkey.as_deref(), Some("seat"));
    assert!(!r.untargeted && r.payment_mode.is_free() && r.amount_sats == 0);
    assert_eq!(r.requested_agent.as_deref(), Some("opencode"));
    assert_eq!(r.visibility, Some(Visibility::Private));
    assert_eq!(r.accepts_delivery, vec!["inline"]);
    assert!(r.task.starts_with(PREFIX));
}

#[test]
fn private_self_trade_accepts_one_real_free_signed_answer() {
    let (chain, _, buyer, policy) = crate::private_content::evidence::inline_fixture_parties(
        true,
        false,
        2_000_000_000,
        vec![],
        "private question",
        "private answer",
        false,
        true,
    );
    assert_eq!(chain.offer.pubkey, chain.claim.pubkey);
    assert!(!chain.offer.content.contains("private question"));
    assert!(!chain.result.content.contains("private answer"));
    let verified = chain
        .validate(&buyer.public_key().to_hex(), &policy)
        .unwrap();
    assert_eq!(verified.answer.as_deref(), Some("private answer"));
}

#[tokio::test]
async fn drain_closes_admission_but_retains_outstanding_work() {
    let lane = Lane::new(DrainSignal::new());
    let first = lane.admit().await.unwrap();
    let worker = first.clone();
    let second = lane.admit().await.unwrap();
    assert!(lane.busy());
    let third = lane.admit();
    tokio::pin!(third);
    assert!(futures_util::poll!(&mut third).is_pending());
    lane.drain.request("test");
    drop(second);
    assert!(third.await.is_none());
    drop(first);
    assert!(lane.busy());
    drop(worker);
    assert!(!lane.busy());
    assert!(lane.admit().await.is_none());
}

#[test]
fn thread_binding_survives_reopen_but_never_resumes_an_unacknowledged_turn() {
    let dir = tempfile::tempdir().unwrap();
    let q = super::Question {
        agent: nostr_sdk::Keys::generate().public_key(),
        channel: uuid::Uuid::new_v4(),
        root: nostr_sdk::EventId::from_byte_array([1; 32]),
        source: nostr_sdk::EventId::from_byte_array([1; 32]),
        prompt: "first".into(),
    };
    let scope = |q: &super::Question, grant: &str, relay: &str, author: &str, h: &str| {
        Thread::new(
            dir.path().join("buzz-claims.sqlite3"),
            grant,
            relay,
            q,
            author,
            h,
        )
    };
    let same = |q: &super::Question| scope(q, "test:1", "relay", "author", "agent");
    let first = same(&q);
    assert_eq!(first.begin().unwrap(), None);
    first.posted("job").unwrap();
    assert!(first.confirm("other", "job").is_none());
    first.confirm("job", "job").unwrap();
    assert!(first.confirm("job", "duplicate").is_none());
    let nested = super::Question {
        source: nostr_sdk::EventId::from_byte_array([2; 32]),
        prompt: "follow-up".into(),
        ..q.clone()
    };
    assert_eq!(
        same(&nested).begin().unwrap(),
        Some(("job".into(), "job".into()))
    );
    same(&nested).confirm("job", "turn2").unwrap();
    assert_eq!(
        same(&q).begin().unwrap(),
        Some(("job".into(), "turn2".into()))
    );
    assert!(same(&nested).begin().is_err()); // disconnect before ACK
    for other in [
        scope(&q, "test:2", "relay", "author", "agent"),
        scope(&q, "test:1", "other", "author", "agent"),
        scope(&q, "test:1", "relay", "other", "agent"),
        scope(&q, "test:1", "relay", "author", "other"),
        same(&super::Question {
            channel: uuid::Uuid::new_v4(),
            ..q.clone()
        }),
        same(&super::Question {
            root: nested.source,
            ..q.clone()
        }),
        same(&super::Question {
            agent: nostr_sdk::Keys::generate().public_key(),
            ..q.clone()
        }),
    ] {
        assert_eq!(other.begin().unwrap(), None);
        assert!(other.begin().is_err()); // crash before post
    }
}

#[test]
fn retry_only_relay_read_errors_never_refusals_or_other_jobs() {
    let view = jobs::JobView {
        job_id: "job".into(),
        offer: None,
        claims: vec![],
        results: vec![],
        live_claim_id: None,
        accepted: None,
        pending: false,
        read_confirmed: true,
        publish_refused: None,
    };
    assert!(matches!(
        checked_read("job", Err(jobs::JobLifecycleError::Relay("timeout".into()))),
        Ok(None)
    ));
    assert!(matches!(checked_read("job", Ok(view.clone())), Ok(Some(_))));
    assert!(checked_read("different", Ok(view.clone())).is_err());
    assert!(
        checked_read(
            "job",
            Ok(jobs::JobView {
                publish_refused: Some("denied".into()),
                ..view
            })
        )
        .is_err()
    );
    assert!(checked_read("job", Err(jobs::JobLifecycleError::Input("invalid".into()))).is_err());
}
