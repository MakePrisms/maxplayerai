//! Session admission and delivery re-derive the route from the original signed
//! question and the current signed follow-up. No thread history is forwarded.
use super::{buyer::message_prompt, route, ReplyBinding};
use crate::{
    home::MaxplayerHome,
    private_content::{self as pc, wire, Error, Result},
    seller_node::{privacy, signer::SignerHandle},
};
use nostr_sdk::{Event, Timestamp};

/// Called only after the session controller checks the live job and turn,
/// and accept_content authenticates the follow-up against its selection.
pub(crate) fn validate(
    home: &MaxplayerHome,
    ctx: &mut pc::channel::ContentContext,
    offer: &Event,
    event: &Event,
    content: &pc::PreparedContent,
    now: u64,
) -> Result<Option<ReplyBinding>> {
    let cfg = &home.config.privacy;
    let pin = cfg.buzz_buyer_pubkey.clone().zip(cfg.buzz_handle.clone());
    let nested = content.body().buzz_question_v1.as_deref();
    let o = wire::validate_private(offer, &ctx.policy.host)?;
    if o.get("discovery") != Some("targeted") || pin.is_none() {
        return if nested.is_none() {
            Ok(None)
        } else {
            Err(Error("Buzz signing disabled"))
        };
    }
    let task = ctx.accept_content(offer, offer, None, None, None, now)?;
    if task.body().buzz_question_v1.is_none() && nested.is_none() {
        return Ok(None);
    }
    let pin = pin.ok_or(Error("missing Buzz buyer"))?;
    // The original deadline governed turn one, not the lifetime of the session.
    let mut binding = route::binding(
        offer,
        &task,
        &ctx.policy,
        ctx.recipient(),
        Some(&pin),
        offer.created_at.as_secs(),
    )?;
    let tags = wire::validate_private(event, &ctx.policy.host)?;
    let start = event.created_at.as_secs();
    let end = wire::decimal(tags.required("param:deadline")?)?;
    let n = u32::try_from(wire::decimal(tags.required("turn")?)?)
        .map_err(|_| Error("invalid Buzz turn"))?;
    if event.kind.as_u16() != 3412
        || event.pubkey != offer.pubkey
        || tags.required("status")? != "turn"
        || n < 2
        || start < offer.created_at.as_secs()
        || start > now.saturating_add(15)
        || end <= start
        || end > start.saturating_add(900)
        || now > end
    {
        return Err(Error("invalid Buzz session scope"));
    }
    let json = nested.ok_or(Error("missing signed Buzz follow-up"))?;
    let q: Event = serde_json::from_str(json).map_err(|_| Error("invalid Buzz follow-up"))?;
    if serde_json::to_string(&q).ok().as_deref() != Some(json)
        || message_prompt(
            &q,
            binding.recipient,
            binding.seller,
            binding.channel,
            &pin.1,
            event.created_at,
            Some(binding.parent),
        )? != content.body().text
    {
        return Err(Error("wrong Buzz follow-up"));
    }
    binding.turn = n.try_into().map_err(|_| Error("invalid Buzz turn"))?;
    Ok(Some(binding))
}

pub(crate) async fn prepare(
    home: &MaxplayerHome,
    signer: &SignerHandle,
    id: &str,
    fid: &str,
    turn: u32,
    answer: &str,
) -> Result<()> {
    if home.config.privacy.buzz_buyer_pubkey.is_none() {
        return Ok(());
    }
    let seller = signer.public_key_hex();
    let Some((mut ctx, offer)) = privacy::known(home, seller, id)? else {
        return Ok(());
    };
    if wire::validate_private(&offer, &ctx.policy.host)?.get("discovery") != Some("targeted") {
        return Ok(());
    }
    let now = Timestamp::now();
    let task = ctx.accept_content(&offer, &offer, None, None, None, now.as_secs())?;
    if task.body().buzz_question_v1.is_none() {
        return Ok(());
    }
    let (claim, award) = ctx
        .store
        .selection(id)?
        .ok_or(Error("missing Buzz selection"))?;
    let event = ctx
        .store
        .event(fid)?
        .ok_or(Error("missing Buzz follow-up"))?;
    let content = ctx.accept_content(
        &event,
        &offer,
        Some(&claim),
        Some(&award),
        None,
        now.as_secs(),
    )?;
    let binding = validate(home, &mut ctx, &offer, &event, &content, now.as_secs())?
        .ok_or(Error("missing Buzz route"))?;
    if binding.turn.get() != turn || event.id.to_hex() != fid || claim.pubkey != binding.seller {
        return Err(Error("wrong Buzz turn"));
    }
    let body = pc::carriers::prepare_content(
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
    let intent = format!("answer:{fid}");
    let at = if let Some(saved) = ctx.store.saved_intent(&intent)? {
        serde_json::from_str::<Event>(
            saved
                .body()
                .buzz_reply_v1
                .as_deref()
                .ok_or(Error("missing saved Buzz reply"))?,
        )
        .map_err(|_| Error("invalid saved Buzz reply"))?
        .created_at
    } else {
        now.max(event.created_at)
    };
    if at < event.created_at || at > now.max(event.created_at) {
        return Err(Error("invalid Buzz signing time"));
    }
    binding
        .prepare_keyed(signer, &mut ctx.store, body.body().clone(), at, intent)
        .await?;
    Ok(())
}
