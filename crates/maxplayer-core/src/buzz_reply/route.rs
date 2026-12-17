//! A pinned buyer may request a first-turn reply only for an authenticated,
//! explicitly addressed question. Channel access is still checked by the buyer.
//! Neither model text nor the public carrier supplies signing instructions.
use super::{buyer::addressed_prompt, ReplyBinding};
use crate::{
    home::MaxplayerHome,
    private_content::{self as pc, wire, Error, Result},
    seller_node::{privacy, signer::SignerHandle},
};
use nostr_sdk::{Event, PublicKey, Timestamp};
use uuid::Uuid;

pub(crate) fn binding(
    offer: &Event,
    task: &pc::PreparedContent,
    policy: &pc::runtime::Policy,
    seller: &str,
    pin: Option<&(String, String)>,
    now: u64,
) -> Result<ReplyBinding> {
    let (buyer, handle) = pin.ok_or(Error("Buzz signing disabled"))?;
    let tags = wire::validate_private(offer, &policy.host)?;
    let end = wire::decimal(tags.required("param:deadline")?)?;
    let start = offer.created_at.as_secs();
    if buyer != &offer.pubkey.to_hex()
        || seller == buyer
        || tags.get("visibility") != Some("private")
        || tags.get("discovery") != Some("targeted")
        || tags.get("amount") != Some("0")
        || tags.get("param:payment") != Some("none")
        || tags.participants.len() != 1
        || !tags.participants.contains(seller)
        || !matches!(tags.values("param:accepts-delivery"),Some([v]) if v=="inline")
        || end <= start
        || end > start.saturating_add(300)
        || now > end
        || start > now.saturating_add(15)
        || task.body().requested_output.as_deref() != Some("text/markdown")
    {
        return Err(Error("invalid Buzz offer scope"));
    }
    wire::bind_content(
        task,
        offer,
        offer,
        None,
        None,
        None,
        &policy.service,
        &policy.host,
    )?;
    let json = task
        .body()
        .buzz_question_v1
        .as_deref()
        .ok_or(Error("missing Buzz question"))?;
    let q: Event = serde_json::from_str(json).map_err(|_| Error("invalid Buzz question"))?;
    if serde_json::to_string(&q).ok().as_deref() != Some(json) {
        return Err(Error("noncanonical Buzz question"));
    }
    let channel = q
        .tags
        .iter()
        .find_map(|tag| match tag.as_slice() {
            [k, v] if k == "h" => Uuid::parse_str(v).ok(),
            _ => None,
        })
        .ok_or(Error("missing Buzz channel"))?;
    let seller = PublicKey::from_hex(seller).map_err(|_| Error("invalid Buzz seller"))?;
    if addressed_prompt(&q, q.pubkey, seller, channel, handle, offer.created_at)?
        != task.body().text
    {
        return Err(Error("Buzz question does not match task"));
    }
    Ok(ReplyBinding {
        channel,
        parent: q.id,
        recipient: q.pubkey,
        seller,
        offer: offer.id,
        turn: std::num::NonZeroU32::MIN,
    })
}

/// Called on the seller delivery worker, before committing the receipt.
/// No route is inferred from an ordinary job's prompt.
pub(crate) async fn prepare(
    home: &MaxplayerHome,
    signer: &SignerHandle,
    id: &str,
    answer: &str,
) -> Result<()> {
    prepare_at(home, signer, id, answer, Timestamp::now()).await
}

pub(super) async fn prepare_at(
    home: &MaxplayerHome,
    signer: &SignerHandle,
    id: &str,
    answer: &str,
    now: Timestamp,
) -> Result<()> {
    let cfg = &home.config.privacy;
    let pin = cfg.buzz_buyer_pubkey.clone().zip(cfg.buzz_handle.clone());
    let seller = signer.public_key_hex();
    if pin.is_none() {
        return Ok(());
    }
    let Some((mut ctx, offer)) = privacy::known(home, seller, id)? else {
        return Ok(());
    };
    let tags = wire::validate_private(&offer, &ctx.policy.host)?;
    if tags.get("discovery") != Some("targeted") {
        return Ok(());
    }
    let task = ctx.accept_content(&offer, &offer, None, None, None, now.as_secs())?;
    if task.body().buzz_question_v1.is_none() {
        return Ok(());
    }
    let route = binding(
        &offer,
        &task,
        &ctx.policy,
        seller,
        pin.as_ref(),
        now.as_secs(),
    )?;
    let (claim, award) = ctx
        .store
        .selection(id)?
        .ok_or(Error("missing Buzz award"))?;
    pc::lifecycle::validate_selection(&offer, &claim, &award, &ctx.policy.host)?;
    if claim.pubkey != route.seller {
        return Err(Error("wrong Buzz award"));
    }
    let content = pc::carriers::prepare_content(
        &offer,
        Some(&claim),
        Some(&award),
        seller,
        &ctx.policy.service,
        pc::ContentType::Answer,
        answer.into(),
        None,
        &ctx.policy.host,
    )?;
    // A retry must use the original signing second, not the new wall clock.
    let at = if let Some(prior) = ctx.store.saved_intent(&format!("answer:{id}"))? {
        let json = prior
            .body()
            .buzz_reply_v1
            .as_deref()
            .ok_or(Error("missing saved Buzz reply"))?;
        serde_json::from_str::<Event>(json)
            .map_err(|_| Error("invalid saved Buzz reply"))?
            .created_at
    } else {
        // binding already bounded the signed start to now + 15s and
        // checked the deadline. Never backdate before buyer admission.
        now.max(offer.created_at)
    };
    if at < offer.created_at || at > now.max(offer.created_at) {
        return Err(Error("invalid Buzz signing time"));
    }
    route
        .prepare_private_answer(signer, &mut ctx.store, content.body().clone(), at)
        .await?;
    Ok(())
}
