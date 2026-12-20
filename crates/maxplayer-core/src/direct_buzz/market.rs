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

// Keep synchronous code inside the existing lifecycle APIs (filesystem,
// private stores, collect) off the seller LocalSet. Cancel on disconnect;
// the worker owns a permit until even a synchronous section has returned.
pub(super) async fn run(
    home: Arc<MaxplayerHome>,
    seller: String,
    harness: String,
    prompt: String,
    drain: DrainSignal,
    permit: Arc<OwnedSemaphorePermit>,
) -> Option<String> {
    let (cancel, mut closed) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::runtime::Handle::current();
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        handle.block_on(async {
            tokio::select! {
                biased;
                _ = &mut closed => None,
                value = answer(&home,&seller,&harness,&prompt,&drain) => value,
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

pub(crate) const PREFIX: &str = "[Maxplayer Buzz single turn v1]\n";
const JOB_SECS: u64 = 300;

pub(crate) fn eligible(cfg: &MaxplayerConfig, harness: &str) -> bool {
    let Some(seat) = &cfg.seller else {
        return false;
    };
    let Ok(policy) = crate::seller_exec::SandboxPolicy::from_config(cfg.sandbox.as_ref()) else {
        return false;
    };
    seat.takes_no_payment
        && seat.rate_sats == 0
        && !harness.is_empty()
        && harness != "any"
        && crate::seller_exec::uncontained_forwarded_credentials(&policy, |_| Some("set".into()))
            .is_empty()
        && seat.agents.iter().any(|a| a == harness)
        && !cfg.agents.get(harness).is_some_and(|p| p.hook.is_some())
        && cfg.sandbox.as_ref().is_some_and(|s| {
            s.container_delivery_enabled(crate::seller_exec::job_identity().0)
                && s.network.as_deref().is_some_and(|n| !n.trim().is_empty())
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

async fn wait(home: &MaxplayerHome, id: &str, stage: WaitFor, until: u64) -> Option<jobs::JobView> {
    while now() < until {
        let view = jobs::get_job_async(
            home,
            jobs::GetJobRequest {
                job_id: id.into(),
                wait_for: Some(stage),
                timeout_secs: Some(10),
                include_display_names: false,
            },
        )
        .await
        .ok()?;
        if view.job_id != id || view.publish_refused.is_some() {
            return None;
        }
        if !view.pending && view.read_confirmed && jobs::view_is_ready(&view, stage) {
            return Some(view);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    None
}

async fn answer(
    home: &MaxplayerHome,
    seller: &str,
    harness: &str,
    prompt: &str,
    drain: &DrainSignal,
) -> Option<String> {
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
    let posted = jobs::post_job_async(home, request(seller, harness, prompt, deadline))
        .await
        .ok()?;
    if posted.publish_refused.is_some() {
        return None;
    }
    let id = posted.job_id;
    eprintln!("seller buzz: private free job posted job_id={id}");
    let view = tokio::select! {
        view = wait(home, &id, WaitFor::Claim, now() + 60) => view?,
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
    let view = wait(home, &id, WaitFor::Result, deadline + 15).await?;
    let result = view.results.iter().find(|r| {
        r.seller_pubkey == seller && r.private_evidence.is_some() && r.inline_answer.is_some()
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
            job_id: id,
            out: None,
            accept_review_verdict: None,
        },
    )
    .await
    .ok()?;
    if !receipt.pay.is_free() || receipt.commit_oid != bind.commit_oid {
        return None;
    }
    bind.inline_answer
        .filter(|s| !s.trim().is_empty() && s.len() <= 4076)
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
