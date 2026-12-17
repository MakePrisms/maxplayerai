//! Private session turns. No history copying, implicit fallback, or network I/O.
//! The caller must persist the accepted head, serialize turns, deduplicate question
//! IDs, reserve quota and recheck live membership before handoff and publication.
use super::*;
use crate::{
    private_content::{ContentType, carriers},
    session,
};
use std::num::NonZeroU32;

/// A cursor pinned to one association generation and one settled trade chain.
/// Construct only after verifying the receipt, reviewing and accepting turn one.
pub struct Thread {
    scope: Association,
    root: EventId,
    offer: Event,
    claim: Event,
    award: Event,
    previous: EventId,
    turn: u32,
}

pub struct Pending {
    event: Event,
    message: PreparedContent,
    binding: ReplyBinding,
    deadline: Timestamp,
}

impl Question {
    pub fn thread(
        &self,
        current: &Association,
        accepted_offer: EventId,
        accepted_result: EventId,
        reviewed_text: &str,
        trade: &PrivateEvidence,
        policy: &Policy,
    ) -> Result<Thread> {
        self.checked_reply(
            current,
            accepted_offer,
            accepted_result,
            reviewed_text,
            trade,
            policy,
        )?;
        if !session::claim_supports_sessions(
            &crate::job_lifecycle::event_to_draft(&trade.claim).tags,
        ) {
            return Err(Error("Buzz seller did not offer a session"));
        }
        Ok(Thread {
            scope: current.clone(),
            root: self.id,
            offer: trade.offer.clone(),
            claim: trade.claim.clone(),
            award: trade.award.clone(),
            previous: accepted_result,
            turn: 1,
        })
    }
}

impl Thread {
    /// The only text submitted to the model is the new addressed prompt.
    pub fn prepare(
        &self,
        current: &Association,
        question: &Event,
        keys: &Keys,
        policy: &Policy,
        deadline: Timestamp,
    ) -> Result<Pending> {
        let s = &self.scope;
        let now = Timestamp::now();
        let turn = self
            .turn
            .checked_add(1)
            .and_then(NonZeroU32::new)
            .ok_or(Error("Buzz turn overflow"))?;
        if current != s
            || keys.public_key() != s.buyer
            || deadline <= now
            || deadline.as_secs() > now.as_secs().saturating_add(900)
        {
            return Err(Error("invalid Buzz session scope or deadline"));
        }
        let text = message_prompt(
            question,
            s.member,
            s.seller,
            s.channel,
            &s.handle,
            now,
            Some(self.root),
        )?;
        let base = carriers::prepare_content(
            &self.offer,
            Some(&self.claim),
            Some(&self.award),
            &s.buyer.to_hex(),
            &policy.service,
            ContentType::FollowUp,
            text.into(),
            None,
            &policy.host,
        )?;
        let mut body = base.body().clone();
        body.buzz_question_v1 =
            Some(serde_json::to_string(question).map_err(|_| Error("invalid Buzz turn"))?);
        let message = PreparedContent::new(body)?;
        let draft = session::followup_draft(&session::FollowUp {
            offer_id: self.offer.id.to_hex(),
            seller_pubkey: s.seller.to_hex(),
            status: session::FollowUpStatus::Turn,
            prev_result_id: Some(self.previous.to_hex()),
            turn: Some(turn.get()),
            deadline_unix: Some(deadline.as_secs()),
            text: None,
        })
        .map_err(|_| Error("invalid Buzz follow-up"))?;
        let event = builders::sign(
            keys,
            carriers::project(
                &self.offer,
                &draft,
                Some(&self.award),
                Some(&message),
                &policy.host,
            )?,
        )?;
        wire::bind_content(
            &message,
            &event,
            &self.offer,
            Some(&self.award),
            Some(&self.claim),
            None,
            &policy.service,
            &policy.host,
        )?;
        Ok(Pending {
            event,
            message,
            deadline,
            binding: ReplyBinding {
                channel: s.channel,
                parent: self.root,
                recipient: s.member,
                seller: s.seller,
                offer: self.offer.id,
                turn,
            },
        })
    }

    /// Advance exactly once, only for the accepted result of this pending turn.
    /// Receipt signature, content review and settlement remain separate gates.
    pub fn advance(
        &mut self,
        current: &Association,
        pending: &Pending,
        accepted_result: EventId,
        reviewed_text: &str,
        trade: &PrivateEvidence,
        policy: &Policy,
    ) -> Result<Event> {
        let r = wire::validate_private(&trade.result, &policy.host)?;
        let f = wire::validate_private(&pending.event, &policy.host)?;
        if current != &self.scope
            || trade.offer != self.offer
            || trade.claim != self.claim
            || trade.award != self.award
            || trade.result.id != accepted_result
            || pending.binding.offer != self.offer.id
            || pending.binding.turn.get().checked_sub(1) != Some(self.turn)
            || f.required("reply")? != self.previous.to_hex()
            || r.required("reply")? != pending.event.id.to_hex()
            || r.required("delivery")? != "inline"
            || r.has("creq")
            || trade.result.created_at > pending.deadline
        {
            return Err(Error("wrong Buzz session result"));
        }
        let verified = trade.validate(&current.buyer.to_hex(), policy)?;
        let content = PreparedContent::decode(
            trade
                .answer_envelope
                .as_deref()
                .ok_or(Error("missing Buzz answer"))?,
        )?;
        let reply: Event = serde_json::from_str(
            content
                .body()
                .buzz_reply_v1
                .as_deref()
                .ok_or(Error("missing signed Buzz answer"))?,
        )
        .map_err(|_| Error("invalid Buzz reply"))?;
        if verified.answer.as_deref() != Some(reviewed_text)
            || !pending.binding.verifies(
                &reply,
                reviewed_text,
                pending.event.created_at,
                pending.deadline,
            )
        {
            return Err(Error("wrong reviewed Buzz session answer"));
        }
        self.turn = pending.binding.turn.get();
        self.previous = accepted_result;
        Ok(reply)
    }
}

impl Pending {
    pub fn carrier(&self) -> &Event {
        &self.event
    }
    pub fn content(&self) -> &PreparedContent {
        &self.message
    }
}
