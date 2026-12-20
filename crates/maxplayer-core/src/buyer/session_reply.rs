//! Session jobs, buyer side (docs/specs/session-jobs.md §8.1, §8.4, §10): `reply`, the turn view
//! `get_job.session`, turn collection, `no_response` release and the seller's per-turn feedback.
//! Every entry point is inert with `[sessions] enabled = false` (unset reads as on).
use super::store::BuyerTurn;
use super::*;
use crate::session::{FollowUp, FollowUpStatus, ReplyPreflight, UncollectedTurn};
use nostr_sdk::JsonUtil;

/// `reply`'s refusal on a job whose turn 1 ended undelivered with its reservation released.
pub(super) const TURN_ONE_RELEASED: &str = "turn 1 ended with no delivery and its reservation was released, so \
     no session started; post a new job";

/// A turn the seller may still answer or the buyer still owes a decision on.
pub(super) fn live(turn: &BuyerTurn) -> bool {
    !matches!(turn.state.as_str(), "refused" | "no_response")
}

/// What the buyer knows about a session, gathered from the store, the relay view and the turn-1 bind.
#[derive(Debug, Default, Clone)]
pub(super) struct Facts {
    pub claim_session: bool,
    pub turn1_delivered: bool,
    pub turn1_collected: bool,
    pub turn1_result: Option<String>,
    pub turns: Vec<BuyerTurn>,
    /// Follow-up id → the result that answers it (relay view, awarded seller only).
    pub delivered: BTreeMap<String, String>,
    /// How the delivered, uncollected turn (if any) will settle: [`uncollected_settle`], filled in
    /// by `reply` only. Never a money input; it picks the refusal's wording.
    pub uncollected_settle: Option<UncollectedTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Next {
    /// A signed follow-up was persisted but never published: re-send THOSE bytes (write-once).
    Resend(BuyerTurn),
    New {
        turn: u32,
        prev_result: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Progress {
    pub uncollected: Option<u32>,
    pub in_flight: bool,
    pub next: Option<Next>,
}

pub(super) fn progress(f: &Facts) -> Progress {
    let p = |uncollected, in_flight, next| Progress {
        uncollected,
        in_flight,
        next,
    };
    if !f.turn1_delivered {
        return p(None, true, None);
    }
    if !f.turn1_collected {
        return p(Some(1), false, None);
    }
    match f.turns.iter().filter(|t| live(t)).max_by_key(|t| t.turn) {
        None => p(
            None,
            false,
            f.turn1_result.clone().map(|prev_result| Next::New {
                turn: 2,
                prev_result,
            }),
        ),
        Some(t) if t.state == "collected" => p(
            None,
            false,
            t.result_id.clone().map(|prev_result| Next::New {
                turn: t.turn + 1,
                prev_result,
            }),
        ),
        Some(t) if t.state == "pending" => p(None, false, Some(Next::Resend(t.clone()))),
        Some(t) if t.state == "delivered" || f.delivered.contains_key(&t.followup_id) => {
            p(Some(t.turn), false, None)
        }
        Some(_) => p(None, true, None),
    }
}

/// The money side of the preflight (§8.1).
#[derive(Debug, Clone, Copy)]
pub(super) struct Money {
    pub price: u64,
    pub per_job_cap: u64,
    pub committed: u64,
    pub cap: u64,
    pub live: bool,
}

/// `reply` in order (§8.1, failure test 4): preflight (refuses with nothing signed, reserved or
/// published) → sign once → persist the exact bytes (write-once) → reserve keyed by the follow-up
/// id → publish → `sent`. A refused reservation frees the turn number; a failed publish leaves the
/// turn `pending` so a retry re-sends the same bytes.
#[allow(clippy::too_many_arguments)]
pub(super) async fn advance<S, R, RF, P, PF>(
    store: &BuyerStore,
    job_id: &str,
    facts: &Facts,
    money: Money,
    deadline_unix: u64,
    now: i64,
    sign: S,
    reserve: R,
    publish: P,
) -> Result<BuyerTurn, String>
where
    S: FnOnce(u32, &str) -> Result<(String, String), String>,
    R: FnOnce(String) -> RF,
    RF: std::future::Future<Output = Result<(), String>>,
    P: FnOnce(BuyerTurn) -> PF,
    PF: std::future::Future<Output = Result<(), String>>,
{
    let p = progress(facts);
    let resend = matches!(p.next, Some(Next::Resend(_)));
    crate::session::reply_preflight(&ReplyPreflight {
        claim_supports_sessions: facts.claim_session,
        session_live: money.live,
        uncollected_turn: p.uncollected.map(|turn| {
            let settle = facts.uncollected_settle.clone().unwrap_or_else(|| {
                UncollectedTurn::CollectRequired("its settlement state was not read".into())
            });
            (turn, settle)
        }),
        turn_in_flight: p.in_flight,
        // A re-send is already counted in `committed`; it adds nothing.
        price_sats: if resend { 0 } else { money.price },
        per_job_cap_sats: money.per_job_cap,
        session_committed_sats: money.committed,
        session_cap_sats: money.cap,
    })
    .map_err(|refusal| refusal.to_string())?;
    let row = match p
        .next
        .ok_or("session state has no previous result to continue")?
    {
        Next::Resend(row) => row,
        Next::New { turn, prev_result } => {
            let (followup_id, event_json) = sign(turn, &prev_result)?;
            store
                .put_turn(
                    &followup_id,
                    job_id,
                    turn,
                    &event_json,
                    money.price,
                    deadline_unix,
                    now,
                )
                .map_err(|e| e.to_string())?
        }
    };
    if row.amount_sats > 0
        && let Err(error) = reserve(row.followup_id.clone()).await
    {
        let _ = store.set_turn_state(&row.followup_id, "refused", None, now);
        return Err(error);
    }
    publish(row.clone()).await?;
    store
        .set_turn_state(&row.followup_id, "sent", None, now)
        .map_err(|e| e.to_string())?;
    Ok(row)
}

/// Release every turn whose deadline passed with no result (`no_response`, §10): the
/// reservation is freed exactly as a feedback-driven release, and `reply` may retry the turn.
/// The caller holds the money lock.
pub(super) fn sweep_no_response(
    store: &BuyerStore,
    facts: &Facts,
    now: i64,
    _money_lock: &tokio::sync::MutexGuard<'_, ()>,
) {
    sweep_no_response_seen_at(store, facts, now, now, _money_lock)
}

/// [`sweep_no_response`] for facts built from a relay read taken at `seen_at`: a turn is released
/// only when that read was at or after its deadline, so a delivery that reached the relay after the
/// read but before the deadline is never released by it. `now` stamps the rows.
pub(super) fn sweep_no_response_seen_at(
    store: &BuyerStore,
    facts: &Facts,
    seen_at: i64,
    now: i64,
    _money_lock: &tokio::sync::MutexGuard<'_, ()>,
) {
    for turn in &facts.turns {
        if matches!(turn.state.as_str(), "pending" | "sent")
            && seen_at >= turn.deadline_unix as i64
            && !facts.delivered.contains_key(&turn.followup_id)
        {
            // Guarded: a delivery recorded since `facts` was read (outside the money lock) keeps
            // the turn, and only a turn this marked releases its reservation, in the same write.
            let (job, n) = (&turn.job_id, turn.turn);
            match store.mark_turn_no_response_and_release(&turn.followup_id, now) {
                Ok(None) => {}
                Ok(Some(
                    reservations::Released::Freed { .. } | reservations::Released::AlreadyReleased,
                )) => crate::opline!(
                    "buyer: session {job} turn {n} got no result by its deadline; reservation released"
                ),
                Ok(Some(reservations::Released::NoReservation)) => crate::opline!(
                    "buyer: session {job} turn {n} got no result by its deadline (it held no reservation)"
                ),
                Ok(Some(reservations::Released::WasSpent)) => crate::opline!(
                    "buyer: session {job} turn {n} is past its deadline, but it is already paid for; the turn is left as it was for its collect to finish"
                ),
                Err(error) => crate::opline!(
                    "buyer: session {job} turn {n} is past its deadline, but marking it no_response failed ({error}); the next sweep retries"
                ),
            }
        }
    }
}

/// Gather [`Facts`] for an awarded job. Also records relay-seen deliveries on their turn rows.
pub(super) fn facts(
    context: &BuyerContext,
    job_id: &str,
    award: &store::AwardRecord,
    view: &job_lifecycle::JobView,
) -> Result<Facts, String> {
    let store = &context.store;
    let claim_session = view
        .claims
        .iter()
        .any(|c| c.claim_id == award.claim_id && c.session);
    let ours = |r: &&job_lifecycle::ResultView| r.seller_pubkey == award.seller_pubkey;
    let turn1_delivered = view
        .results
        .iter()
        .filter(ours)
        .any(|r| r.is_turn_one_delivery());
    let bind =
        job_lifecycle::load_accepted_bind(&context.home, job_id).map_err(|e| e.to_string())?;
    // An accept-bind is a delivery too, when the result event itself is gone from the view (pruned
    // by the relay, or withheld by review in get_job): turn 1 is accepted, only payment may remain.
    let turn1_delivered = turn1_delivered || bind.is_some();
    let turn1_collected = bind.as_ref().is_some_and(|bind| {
        if bind.payment_mode.is_free() {
            collect::free_collect_record_path(&context.home, job_id).exists()
        } else {
            matches!(
                store.reservation(job_id),
                Ok(Some((reservations::ReservationState::Spent, _)))
            )
        }
    });
    let delivered: BTreeMap<String, String> = view
        .results
        .iter()
        .filter(ours)
        .filter(|r| r.has_delivery())
        .filter_map(|r| r.session.reply.clone().map(|f| (f, r.result_id.clone())))
        .collect();
    let now = now_unix();
    let mut turns = store.session_turns(job_id).map_err(|e| e.to_string())?;
    for turn in &mut turns {
        if turn.state == "sent"
            && let Some(result) = delivered.get(&turn.followup_id)
        {
            // Guarded: this may run outside the money lock, so a turn settled, refused or released
            // since it was read keeps that state (re-read here) and is never set back to delivered.
            if store
                .mark_turn_delivered(&turn.followup_id, result, now)
                .map_err(|e| e.to_string())?
            {
                turn.state = "delivered".into();
                turn.result_id = Some(result.clone());
            } else {
                *turn = store
                    .turn(&turn.followup_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("session turn {} vanished", turn.followup_id))?;
            }
        }
    }
    Ok(Facts {
        claim_session,
        turn1_delivered,
        turn1_collected,
        turn1_result: bind.map(|b| b.result_id),
        turns,
        delivered,
        uncollected_settle: None,
    })
}

/// How the delivered, uncollected turn `turn` of `job_id` will settle, read off the very object
/// `get_job` returns as `settlement` ([`settlement::facts`] + [`settlement::hint`]: the reservation,
/// the recorded settle refusal ([`settlement::note_refusal`]), the review hold
/// ([`settlement::turn_review_hold`] / [`settlement::auto_settle_review_hold`]) and whether the
/// turn's funds are held), so `reply` and `get_job.settlement` can never disagree. Read-only.
pub(super) fn uncollected_settle(
    context: &BuyerContext,
    job_id: &str,
    turn: u32,
) -> UncollectedTurn {
    // `reply` runs only on an awarded job, and the turn is delivered (that is why it is uncollected).
    match settlement::facts(context, job_id, true, true) {
        Ok(facts) => classify_settlement(&settlement::hint(&facts), turn),
        Err(error) => UncollectedTurn::CollectRequired(format!(
            "its settlement state could not be read: {error}"
        )),
    }
}

/// `settling` (the delivery watcher is on it, review in flight included) means wait; `settled`
/// means the watcher won the race and a retry goes through. Anything else (`failed`,
/// `collect_required`, a different turn) is not going to settle on its own: say why.
fn classify_settlement(hint: &Value, turn: u32) -> UncollectedTurn {
    let state = hint["state"].as_str().unwrap_or("unknown");
    let ours = hint["turn"].as_u64() == Some(u64::from(turn));
    if ours && hint["mode"] == settlement::MODE_AUTO && matches!(state, "settling" | "settled") {
        return UncollectedTurn::Settling;
    }
    let reason = match (state, hint["error"].as_str()) {
        (_, Some(error)) => format!("{state}: {error}"),
        ("collect_required", None) => {
            "collect_required: the daemon holds no reservation for it".to_owned()
        }
        _ => state.to_owned(),
    };
    UncollectedTurn::CollectRequired(reason)
}

#[derive(Debug, Deserialize)]
struct ReplyParams {
    job_id: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    deadline_secs: Option<u64>,
    #[serde(default)]
    max_session_sats: Option<u64>,
    #[serde(default)]
    close: bool,
}

/// The session cap a `reply` reserves against (§8.1): `reply max_session_sats` > the cap stored
/// with the session (set by `post_job max_session_sats` or an earlier `reply`) > `[sessions]
/// session_cap_sats` > `10 x` the price.
pub(super) fn session_cap(
    explicit: Option<u64>,
    stored: Option<u64>,
    sessions: &crate::home::SessionsConfig,
    price: u64,
) -> u64 {
    explicit
        .or(stored)
        .unwrap_or_else(|| sessions.cap_for(None, price))
}

pub(super) fn disabled() -> String {
    "sessions are disabled on this buyer ([sessions] enabled = false); post a new job".into()
}

pub(super) async fn reply(context: &Arc<BuyerContext>, id: Value, params: Value) -> Response {
    if !context.home.config.sessions.enabled() {
        return Response::err(id, CODE_REFUSED, disabled());
    }
    let params: ReplyParams = match serde_json::from_value(params) {
        Ok(params) => params,
        Err(error) => {
            return Response::err(id, CODE_METHOD_NOT_FOUND, format!("reply params: {error}"));
        }
    };
    match reply_inner(context, params).await {
        Ok(body) => Response::ok(id, body),
        Err(error) => Response::err(id, CODE_REFUSED, error),
    }
}

/// The signed job chain a follow-up is projected against: `Some` on a private v2 job.
struct Private {
    offer: nostr_sdk::Event,
    claim: nostr_sdk::Event,
    award: nostr_sdk::Event,
}

/// Privacy is read from turn 1's accept-bind (the signed offer it retained), never guessed: a
/// private job's follow-up must never go out as public `i` text.
fn private_chain(home: &MaxplayerHome, job_id: &str) -> Result<Option<Private>, String> {
    let bind = job_lifecycle::load_accepted_bind(home, job_id)
        .map_err(|e| e.to_string())?
        .ok_or("collect turn 1 first")?;
    Ok(bind.private_evidence.and_then(|e| {
        (!crate::private_content::public_v2::is_public(&e.offer)).then_some(Private {
            offer: e.offer,
            claim: e.claim,
            award: e.award,
        })
    }))
}

async fn reply_inner(context: &Arc<BuyerContext>, params: ReplyParams) -> Result<Value, String> {
    let home = &context.home;
    let job_id = params.job_id.as_str();
    let guard = context.money_lock.lock().await;
    let award = context
        .store
        .award_record(job_id)
        .map_err(|e| e.to_string())?
        .ok_or("no award for this job; reply continues an awarded session job")?;
    let keys = buyer_keys(home)?;
    let keys = &keys;
    let now = now_unix();
    let view = job_lifecycle::fetch_job_view_async(home, keys, job_id, RELAY_TIMEOUT, now as u64)
        .await
        .map_err(|e| e.to_string())?;
    let offer = view.offer.as_ref().ok_or("offer not found on the relay")?;
    let facts = facts(context, job_id, &award, &view)?;
    sweep_no_response(&context.store, &facts, now, &guard);
    let mut facts = self::facts(context, job_id, &award, &view)?;
    if let Some(turn) = progress(&facts).uncollected {
        facts.uncollected_settle = Some(uncollected_settle(context, job_id, turn));
    }
    if params.close {
        drop(guard);
        send_close(context, job_id, &award.seller_pubkey).await?;
        return Ok(json!({"job_id": job_id, "session": "closed"}));
    }
    let text = params
        .text
        .filter(|t| !t.trim().is_empty())
        .ok_or("reply needs non-empty text (or close: true)")?;
    // Not "a turn is already in flight": turn 1 is over and nothing will answer it. A claim with no
    // session support keeps its own refusal (the preflight below).
    if facts.claim_session && turn_one_released(context, job_id, &facts) {
        return Err(TURN_ONE_RELEASED.into());
    }
    let price = if offer.payment_mode.is_free() {
        0
    } else {
        offer.amount_sats
    };
    let row = context
        .store
        .session_row(job_id)
        .map_err(|e| e.to_string())?;
    let cap = session_cap(
        params.max_session_sats,
        row.as_ref().map(|(cap, _)| *cap),
        &home.config.sessions,
        price,
    );
    let money = Money {
        price,
        per_job_cap: if price == 0 {
            u64::MAX
        } else {
            BudgetGate::from_home(home)
                .map_err(|e| e.to_string())?
                .per_job_cap()
        },
        committed: context
            .store
            .session_committed_sats(job_id)
            .map_err(|e| e.to_string())?,
        cap,
        live: row.as_ref().is_none_or(|(_, state)| state == "open"),
    };
    let deadline = now as u64
        + params
            .deadline_secs
            .unwrap_or(crate::session::DEFAULT_TURN_DEADLINE_SECS);
    let private = if facts.turn1_collected {
        private_chain(home, job_id)?
    } else {
        None
    };
    let quoted = claim_creq_mints(&view, &award.claim_id);
    let seller = award.seller_pubkey.clone();
    let sign = |turn: u32, prev: &str| -> Result<(String, String), String> {
        sign_turn(
            home,
            keys,
            job_id,
            &seller,
            private.as_ref(),
            turn,
            prev,
            deadline,
            &text,
        )
    };
    let reserve = |followup_id: String| async move {
        let ceiling = award_ceiling(context, &followup_id, &quoted, price).await?;
        context
            .store
            .reserve_at(&followup_id, price, &ceiling, now_unix())
            .map(|_| ())
            .map_err(|refused| refused.to_string())
    };
    let is_private = private.is_some();
    let publish = |row: BuyerTurn| async move {
        let event = nostr_sdk::Event::from_json(&row.event_json).map_err(|e| e.to_string())?;
        if is_private {
            // The carrier and its encrypted copies sit in the durable content outbox; a failed
            // flush here is retried by the content worker, never re-signed.
            flush_private(home, keys).await;
            return Ok(());
        }
        match context.relay.publish(event).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(format!("follow-up publish: {error}")),
            Err(error) => Err(format!("follow-up publish: {error}")),
        }
    };
    let turn = advance(
        &context.store,
        job_id,
        &facts,
        money,
        deadline,
        now,
        sign,
        reserve,
        publish,
    )
    .await?;
    context
        .store
        .open_session(job_id, cap, now)
        .map_err(|e| e.to_string())?;
    if params.max_session_sats.is_some() {
        context
            .store
            .set_session_cap(job_id, cap, now)
            .map_err(|e| e.to_string())?;
    }
    drop(guard);
    Ok(json!({
        "job_id": job_id,
        "followup_id": turn.followup_id,
        "turn": turn.turn,
        "deadline_unix": turn.deadline_unix,
        "reserved_sats": turn.amount_sats,
        "session_cap_sats": cap,
    }))
}

// Both the buyer daemon and the seller's self-sponsored lane use the
// same signed carrier and encrypted outbox. Only the daemon supports public turns.
fn sign_turn(
    home: &MaxplayerHome,
    keys: &nostr_sdk::Keys,
    job_id: &str,
    seller: &str,
    private: Option<&Private>,
    turn: u32,
    prev: &str,
    deadline: u64,
    text: &str,
) -> Result<(String, String), String> {
    let followup = FollowUp {
        offer_id: job_id.to_owned(),
        seller_pubkey: seller.to_owned(),
        status: FollowUpStatus::Turn,
        prev_result_id: Some(prev.to_owned()),
        turn: Some(turn),
        deadline_unix: Some(deadline),
        text: private.is_none().then(|| text.to_owned()),
    };
    let draft = crate::session::followup_draft(&followup).map_err(|e| e.to_string())?;
    let Some(chain) = private else {
        let event = sign_draft(keys, &draft)?;
        return Ok((event.id.to_hex(), event.as_json()));
    };
    use crate::private_content as pc;
    let mut ctx = pc::channel::ContentContext::open(home, &keys.public_key().to_hex())
        .map_err(|e| e.to_string())?;
    let content = ctx
        .prepare(
            &format!("followup:{job_id}:{turn}:{deadline}"),
            &chain.offer,
            Some(&chain.claim),
            Some(&chain.award),
            pc::ContentType::FollowUp,
            text.to_owned(),
            None,
        )
        .map_err(|e| e.to_string())?;
    let draft = pc::carriers::project(
        &chain.offer,
        &draft,
        Some(&chain.award),
        Some(&content),
        &ctx.policy.host,
    )
    .map_err(|e| e.to_string())?;
    let event = sign_draft(keys, &draft)?;
    ctx.enqueue(
        &event,
        &chain.offer,
        Some(&chain.claim),
        Some(&chain.award),
        None,
        &content,
    )
    .map_err(|e| e.to_string())?;
    Ok((event.id.to_hex(), event.as_json()))
}

#[cfg(all(unix, feature = "acp"))]
pub(crate) async fn sponsored_turn(
    home: &MaxplayerHome,
    keys: &nostr_sdk::Keys,
    job_id: &str,
    turn: u32,
    prev: &str,
    deadline: u64,
    text: &str,
) -> Result<String, String> {
    let chain = private_chain(home, job_id)?.ok_or("expected private session")?;
    if chain.offer.pubkey != keys.public_key() || chain.claim.pubkey != keys.public_key() {
        return Err("not a self-sponsored session".into());
    }
    let (id, _) = sign_turn(
        home,
        keys,
        job_id,
        &keys.public_key().to_hex(),
        Some(&chain),
        turn,
        prev,
        deadline,
        text,
    )?;
    flush_private(home, keys).await;
    Ok(id)
}

fn sign_draft(
    keys: &nostr_sdk::Keys,
    draft: &crate::gateway::EventDraft,
) -> Result<nostr_sdk::Event, String> {
    crate::gateway::nostr::event_builder(draft)
        .map_err(|e| e.to_string())?
        .sign_with_keys(keys)
        .map_err(|e| e.to_string())
}

async fn flush_private(home: &MaxplayerHome, keys: &nostr_sdk::Keys) {
    use crate::private_content as pc;
    let Ok(mut ctx) = pc::channel::ContentContext::open(home, &keys.public_key().to_hex()) else {
        return;
    };
    if let Ok(mut relay) =
        pc::session::AuthenticatedContentRelay::connect(keys, &home.config.relay_url).await
    {
        let _ = pc::session::flush(&mut ctx.store, keys, &mut relay, 64).await;
        relay.disconnect().await;
    }
}

pub(crate) fn close_event(
    home: &MaxplayerHome,
    keys: &nostr_sdk::Keys,
    job_id: &str,
    seller: &str,
) -> Result<nostr_sdk::Event, String> {
    let draft = crate::session::followup_draft(&FollowUp {
        offer_id: job_id.to_owned(),
        seller_pubkey: seller.to_owned(),
        status: FollowUpStatus::Close,
        prev_result_id: None,
        turn: None,
        deadline_unix: None,
        text: None,
    })
    .map_err(|e| e.to_string())?;
    let draft = match private_chain(home, job_id)? {
        Some(chain) => {
            let policy = crate::private_content::runtime::Policy::from_home(home)
                .map_err(|e| e.to_string())?;
            crate::private_content::carriers::project(
                &chain.offer,
                &draft,
                Some(&chain.award),
                None,
                &policy.host,
            )
            .map_err(|e| e.to_string())?
        }
        None => draft,
    };
    sign_draft(keys, &draft)
}

/// The `close` follow-up (§2.1): no turn fields, never paid; the session closes locally at once.
pub(super) async fn send_close(
    context: &BuyerContext,
    job_id: &str,
    seller: &str,
) -> Result<(), String> {
    let home = &context.home;
    let keys = buyer_keys(home)?;
    let event = close_event(home, &keys, job_id, seller)?;
    context
        .store
        .close_session(job_id, now_unix())
        .map_err(|e| e.to_string())?;
    match context.relay.publish(event).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(format!(
            "close published nowhere ({error}); the session is closed locally"
        )),
        Err(error) => Err(format!(
            "close published nowhere ({error}); the session is closed locally"
        )),
    }
}

/// The turn `get_job.session` describes: the newest follow-up the buyer sent (any state), or turn 1
/// when none was sent. `result_id` is THAT turn's result only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CurrentTurn {
    pub turn: u32,
    /// The follow-up row's state; `None` for turn 1.
    pub followup_state: Option<String>,
    pub result_id: Option<String>,
}

pub(super) fn current_turn(facts: &Facts) -> CurrentTurn {
    match facts.turns.iter().max_by_key(|t| (t.turn, t.deadline_unix)) {
        Some(t) => CurrentTurn {
            turn: t.turn,
            followup_state: Some(t.state.clone()),
            result_id: facts
                .delivered
                .get(&t.followup_id)
                .cloned()
                .or_else(|| t.result_id.clone()),
        },
        None => CurrentTurn {
            turn: 1,
            followup_state: None,
            result_id: facts.turn1_result.clone(),
        },
    }
}

/// `turn_status` for the current turn. "Absent ⇒ `done`" (§2.3) is a rule about a RESULT's tag, so
/// it applies only when the turn has one. Without a result: `refused` (the seller's feedback refused
/// or failed it, e.g. `no_sentinel`), `no_response` (deadline passed), else `pending`. Never `done`.
pub(super) fn turn_status_for(
    followup_state: Option<&str>,
    result: Option<&job_lifecycle::ResultSession>,
) -> String {
    if let Some(session) = result {
        return session
            .turn_status
            .clone()
            .unwrap_or_else(|| crate::session::TurnStatus::Done.as_str().into());
    }
    match followup_state {
        Some("refused") => "refused",
        Some("no_response") => "no_response",
        _ => "pending",
    }
    .into()
}

/// Release the job's turns whose deadline passed with no result ([`sweep_no_response_seen_at`],
/// under the money lock, on facts re-read under it). `get_job` runs this ONCE, before it builds
/// `settlement` and before `protect_job_view` may withhold result fields, so `settlement` and
/// `session` read the same turn state: with the sweep inside [`view`], the first read after a
/// turn's deadline returned `session.turn_status: no_response` beside a `settlement` note saying
/// that turn was still in flight. `seen_at`: when `view` was read from the relay (taken before the
/// read), the only clock a missing delivery is judged against.
pub(super) async fn sweep_overdue_turns(
    context: &BuyerContext,
    view: &job_lifecycle::JobView,
    seen_at: i64,
) {
    // An unanswered or offer-less read lists no results because it read none: releasing on it would
    // drop an on-time delivery already on the relay for good (`mark_turn_delivered` needs `sent`).
    // With the offer read, a session job's results come from the v2 history read, which fails the
    // whole view rather than return a partial list. Every job `post_job` makes is v2; a legacy v1
    // offer's result read can still time out as an empty list (see `JobView::read_confirmed`).
    if !context.home.config.sessions.enabled() || !view.read_confirmed || view.offer.is_none() {
        return;
    }
    let job_id = view.job_id.as_str();
    // A one-off job has no turns: skip the facts read (and its accept-bind load).
    if !matches!(context.store.session_turns(job_id), Ok(turns) if !turns.is_empty()) {
        return;
    }
    let Ok(Some(award)) = context.store.award_record(job_id) else {
        return;
    };
    let overdue = |facts: &Facts| {
        facts.turns.iter().any(|t| {
            matches!(t.state.as_str(), "pending" | "sent")
                && seen_at >= t.deadline_unix as i64
                && !facts.delivered.contains_key(&t.followup_id)
        })
    };
    match facts(context, job_id, &award, view) {
        Ok(facts) if overdue(&facts) => {}
        _ => return,
    }
    let guard = context.money_lock.lock().await;
    let Ok(facts) = facts(context, job_id, &award, view) else {
        return;
    };
    sweep_no_response_seen_at(&context.store, &facts, seen_at, now_unix(), &guard);
}

/// Turn 1 is over with nothing delivered or collected and the job's reservation released (a seller
/// failure report, or the claim's deadline passing with no delivery): no session started, and no
/// turn is in flight whatever [`progress`] says of an undelivered turn 1. "Delivered" counts a
/// result the review withheld from this view and an accept-bind (`Facts::turn1_delivered`).
fn turn_one_released(context: &BuyerContext, job_id: &str, facts: &Facts) -> bool {
    facts.turns.is_empty()
        && !facts.turn1_delivered
        && !facts.turn1_collected
        && matches!(
            context.store.reservation(job_id),
            Ok(Some((super::reservations::ReservationState::Released, _)))
        )
}

/// `get_job.session` (§10). `None` unless sessions are enabled and the job is a session job.
/// `delivered`: the awarded seller delivered, read by `get_job` before `protect_job_view` may
/// withhold a result's fields (an inline answer the review has not passed reads as no delivery).
pub(super) fn view(
    context: &BuyerContext,
    view: &job_lifecycle::JobView,
    delivered: bool,
) -> Option<Value> {
    if !context.home.config.sessions.enabled() {
        return None;
    }
    let job_id = view.job_id.as_str();
    let award = context.store.award_record(job_id).ok().flatten()?;
    let row = context.store.session_row(job_id).ok().flatten();
    // `get_job` released overdue turns already (`sweep_overdue_turns`), before `settlement`.
    let mut facts = facts(context, job_id, &award, view).ok()?;
    facts.turn1_delivered |= delivered && facts.turns.is_empty();
    // A row opened only by `post_job max_session_sats` (open, no turn yet) is not evidence of a
    // session: the claim decides, as before.
    let post_only = row.as_ref().is_some_and(|(_, s)| s == "open") && facts.turns.is_empty();
    if !facts.claim_session && (row.is_none() || post_only) {
        return Some(json!({"supported": false}));
    }
    let latest = facts.turns.iter().max_by_key(|t| (t.turn, t.deadline_unix));
    let current = current_turn(&facts);
    let progress = progress(&facts);
    // The seller's failure of the CURRENT turn, as recorded from its feedback: turn ≥ 2 by its
    // follow-up id; turn 1 by the job id, and only while turn 1 has no delivery, was never
    // collected and the job's reservation is still the released one (the session never started;
    // a job paid or reserved again shows no failure, as get_job's `seller_failure`).
    let turn_one_over = turn_one_released(context, job_id, &facts);
    let failure_key = match latest {
        Some(t) if t.state == "refused" => Some(t.followup_id.as_str()),
        None if turn_one_over => Some(job_id),
        _ => None,
    };
    let failure = failure_key.and_then(|key| {
        super::seller_failure::json(context, key, latest.map(|t| t.followup_id.as_str()))
    });
    let turn_one_failed = latest.is_none() && failure.is_some();
    // Released without a failure report (the claim's deadline passed): the seller never answered
    // turn 1. It reads `no_response`, as a later turn past its deadline does,
    // not `running`/`pending` (`progress` counts any undelivered turn 1 as in flight).
    let turn_one_unanswered = turn_one_over && !turn_one_failed;
    let status = match row.as_ref().map(|(_, s)| s.as_str()) {
        Some("closed") => "closed",
        Some("expired") => "expired",
        _ if turn_one_failed => "failed",
        _ if turn_one_unanswered => "no_response",
        _ if progress.in_flight => "running",
        _ if latest.is_some_and(|t| t.state == "no_response") => "no_response",
        _ => "parked",
    };
    // The CURRENT turn's own result, and nothing else: turn n's status must never be read off
    // turn n-1's delivery (rc2: a refused turn 3 reported `done` from turn 1's result).
    let result = view.results.iter().find(|r| match &current.result_id {
        Some(id) => &r.result_id == id,
        None => {
            current.followup_state.is_none()
                && r.seller_pubkey == award.seller_pubkey
                && r.is_turn_one_delivery()
        }
    });
    let turn = current.turn;
    let turn_status = if turn_one_failed {
        "refused".to_owned()
    } else if turn_one_unanswered {
        "no_response".to_owned()
    } else {
        turn_status_for(
            current.followup_state.as_deref(),
            result.map(|r| &r.session),
        )
    };
    // The lifetime hint counts from the newest delivery of the session, whichever turn it was.
    let last_delivery = view
        .results
        .iter()
        .filter(|r| r.seller_pubkey == award.seller_pubkey && r.has_delivery())
        .max_by_key(|r| r.created_at);
    let question = result
        .filter(|_| turn_status == crate::session::TurnStatus::NeedsInput.as_str())
        .and_then(|r| r.inline_answer.clone());
    Some(json!({
        "supported": facts.claim_session,
        "turn": turn,
        "status": status,
        "turn_status": turn_status,
        "question": question,
        "context_reset": result.is_some_and(|r| r.session.context_reset),
        // Why the seller failed the current turn ({reason_code, reason}); null otherwise.
        "refusal": failure,
        "uncollected_turn": progress.uncollected,
        // The SELLER's lifetime decides; this is the default counted from the last delivery.
        "expires_hint": last_delivery.map(|r| r.created_at + crate::home::DEFAULT_SESSION_LIFETIME_SECS),
    }))
}

/// The turn a `collect` call settles (§8.4): `turn` when named (≥ 2), else the newest delivered,
/// uncollected turn once turn 1 is collected. `None` ⇒ turn 1, today's path.
pub(super) async fn collect_target(
    context: &BuyerContext,
    job_id: &str,
    turn: Option<u32>,
) -> Result<Option<BuyerTurn>, String> {
    if !context.home.config.sessions.enabled() || turn == Some(1) {
        return Ok(None);
    }
    let turns = context
        .store
        .session_turns(job_id)
        .map_err(|e| e.to_string())?;
    if let Some(n) = turn {
        return turns
            .into_iter()
            .find(|t| t.turn == n && live(t))
            .map(Some)
            .ok_or_else(|| format!("no live turn {n} for job {job_id}"));
    }
    let Some(award) = context
        .store
        .award_record(job_id)
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let keys = buyer_keys(&context.home)?;
    let view = job_lifecycle::fetch_job_view_async(
        &context.home,
        &keys,
        job_id,
        RELAY_TIMEOUT,
        now_unix() as u64,
    )
    .await
    .map_err(|e| e.to_string())?;
    let facts = facts(context, job_id, &award, &view)?;
    if !facts.turn1_collected {
        return Ok(None);
    }
    Ok(facts
        .turns
        .into_iter()
        .filter(|t| t.state == "delivered")
        .max_by_key(|t| t.turn))
}

/// What a [`TurnPay`] returns: the sealed collect's own result type.
pub(super) type TurnPayFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<collect::CollectOutcome, collect::CollectError>>
            + Send
            + 'a,
    >,
>;

/// The pay step of a turn settle, behind a seam so the ordering, lock and review-hold guards can be
/// driven without a mint. Production is [`SealedTurnPay`]: the sealed `collect_turn_async` (accept,
/// verify, budget gate, wallet send, settle), and nothing else.
pub(super) trait TurnPay: Send + Sync {
    fn pay<'a>(
        &'a self,
        home: &'a MaxplayerHome,
        gate: Option<&'a mut BudgetGate>,
        row: &'a BuyerTurn,
        earlier: &'a [String],
    ) -> TurnPayFuture<'a>;
}

/// The only production [`TurnPay`]: `collect_turn_async`, the path `collect turn=<n>` has always run.
pub(super) struct SealedTurnPay;

impl TurnPay for SealedTurnPay {
    fn pay<'a>(
        &'a self,
        home: &'a MaxplayerHome,
        gate: Option<&'a mut BudgetGate>,
        row: &'a BuyerTurn,
        earlier: &'a [String],
    ) -> TurnPayFuture<'a> {
        Box::pin(collect::collect_turn_async(
            home,
            gate,
            &row.job_id,
            &row.followup_id,
            row.turn,
            earlier,
        ))
    }
}

/// Settle one turn ≥ 2 under the money lock: pay-then-flip on the follow-up's reservation, exactly
/// as turn 1 (`settle_after_pay`), then mark it collected. The `collect` RPC's turn path.
pub(super) async fn settle_turn(
    context: &BuyerContext,
    row: &BuyerTurn,
) -> Result<collect::CollectOutcome, String> {
    settle_turn_with(context, row, &SealedTurnPay).await
}

pub(super) async fn settle_turn_with(
    context: &BuyerContext,
    row: &BuyerTurn,
    pay: &dyn TurnPay,
) -> Result<collect::CollectOutcome, String> {
    let guard = context.money_lock.lock().await;
    settle_turn_locked(context, row, &guard, pay).await
}

/// [`settle_turn`]'s body; the caller holds the money lock (the guard is the proof).
async fn settle_turn_locked(
    context: &BuyerContext,
    row: &BuyerTurn,
    _money_lock: &tokio::sync::MutexGuard<'_, ()>,
    pay: &dyn TurnPay,
) -> Result<collect::CollectOutcome, String> {
    let earlier: Vec<BuyerTurn> = context
        .store
        .session_turns(&row.job_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|t| t.turn < row.turn && t.state == "collected")
        .collect();
    if earlier.len() + 2 != row.turn as usize {
        return Err(format!("collect turn {} first", earlier.len() + 2));
    }
    let earlier: Vec<String> = earlier.into_iter().map(|t| t.followup_id).collect();
    let mut gate = if row.amount_sats == 0 {
        None
    } else {
        Some(BudgetGate::from_home(&context.home).map_err(|e| e.to_string())?)
    };
    let (outcome, _) = lifecycle::settle_after_pay(
        &context.store,
        &row.followup_id,
        now_unix(),
        || pay.pay(&context.home, gate.as_mut(), row, &earlier),
        |outcome| outcome.pay.amount_sats(),
    )
    .await
    .map_err(|error| match error {
        SettleError::Pay(error) => error.to_string(),
        SettleError::Store(error) => error.to_string(),
    })?;
    let result = job_lifecycle::load_accepted_bind(&context.home, &row.followup_id)
        .ok()
        .flatten()
        .map(|b| b.result_id);
    context
        .store
        .set_turn_state(&row.followup_id, "collected", result.as_deref(), now_unix())
        .map_err(|e| e.to_string())?;
    invalidate_reconcile_snapshot(context).await;
    Ok(outcome)
}

/// Turn 1 of `job_id` is settled: its reservation is `spent`, or its free collect record exists
/// (the same two facts [`facts`] reads as `turn1_collected`). No turn ≥ 2 settles before it.
pub(super) fn turn_one_settled(context: &BuyerContext, job_id: &str) -> bool {
    matches!(
        context.store.reservation(job_id),
        Ok(Some((reservations::ReservationState::Spent, _)))
    ) || collect::free_collect_record_path(&context.home, job_id).exists()
}

/// The turn's price is still held, so the watcher may settle it: its follow-up reservation is
/// `reserved`, or it is a free turn that reserved nothing (no row until it settles). The per-row
/// form of [`store::BuyerStore::unsettled_turn_job_ids`]. An unreadable ledger is "not held": the
/// watcher then leaves the turn to `collect` rather than act on a guess.
pub(super) fn turn_funds_held(context: &BuyerContext, turn: &BuyerTurn) -> bool {
    match context.store.reservation(&turn.followup_id) {
        Ok(Some((reservations::ReservationState::Reserved, _))) => true,
        Ok(None) => turn.amount_sats == 0,
        _ => false,
    }
}

/// The lowest live turn that is not settled yet. Settling strictly in turn order is the rule
/// (`settle_turn_locked` also refuses out of order): the watcher only ever looks at this one turn
/// per job, so turn n is never paid while turn n − 1 is outstanding.
pub(super) fn next_unsettled_turn(turns: &[BuyerTurn]) -> Option<&BuyerTurn> {
    turns
        .iter()
        .filter(|t| live(t) && t.state != "collected")
        .min_by_key(|t| t.turn)
}

/// The event carries `["e", followup_id, "", "reply"]`: a result answering that follow-up.
fn replies_to(event: &nostr_sdk::Event, followup_id: &str) -> bool {
    event.tags.iter().any(|tag| {
        let p = tag.as_slice();
        p.first().map(String::as_str) == Some("e")
            && p.get(1).map(String::as_str) == Some(followup_id)
            && p.get(3).map(String::as_str) == Some("reply")
    })
}

/// How long after a turn's deadline the periodic sweep still reads the relay for its result. A
/// result event that names the job, and `get_job` (which records deliveries on the turn rows),
/// still reach a turn past this; only the blind once-a-minute relay read stops.
const SENT_TURN_REFRESH_GRACE_SECS: i64 = 600;

/// Record relay-seen deliveries on the job's `sent` turn rows ([`facts`] flips them to
/// `delivered`). `false` when the relay or the award could not be read; the next pass retries.
async fn refresh_deliveries(context: &BuyerContext, job_id: &str) -> bool {
    let Ok(Some(award)) = context.store.award_record(job_id) else {
        return false;
    };
    let Ok(keys) = buyer_keys(&context.home) else {
        return false;
    };
    match job_lifecycle::fetch_job_view_async(
        &context.home,
        &keys,
        job_id,
        RELAY_TIMEOUT,
        now_unix() as u64,
    )
    .await
    {
        Ok(view) => facts(context, job_id, &award, &view).is_ok(),
        Err(error) => {
            crate::opline!("buyer: delivery watcher could not read session {job_id} ({error})");
            false
        }
    }
}

/// The delivery watcher's session pass (docs/specs/session-jobs.md §8.4): settle delivered turns
/// ≥ 2 through [`settle_turn`]'s body, the same pay-then-flip `collect turn=<n>` runs, with no new
/// pay path. Called from `settle_awarded` on a result event (narrowed to the jobs it references),
/// the periodic sweep and the boot sweep. It never closes a session.
pub(super) async fn settle_delivered_turns(
    context: &BuyerContext,
    wake: Option<&nostr_sdk::Event>,
    pay: &dyn TurnPay,
) {
    if !context.home.config.sessions.enabled() {
        return;
    }
    let jobs = match context.store.unsettled_turn_job_ids() {
        Ok(jobs) => jobs,
        Err(error) => {
            crate::opline!(
                "buyer: delivery watcher could not read session turns ({error}); will retry"
            );
            return;
        }
    };
    for job_id in jobs {
        if wake.is_some_and(|event| !job_lifecycle::event_references_job(event, &job_id)) {
            continue;
        }
        settle_job_turns(context, &job_id, wake, pay).await;
    }
}

/// Settle `job_id`'s delivered turns in order, stopping at the first one that is not delivered,
/// held by review, outside the watcher's authority, or refused.
async fn settle_job_turns(
    context: &BuyerContext,
    job_id: &str,
    wake: Option<&nostr_sdk::Event>,
    pay: &dyn TurnPay,
) {
    if !turn_one_settled(context, job_id) {
        return; // Turn 1 settles first (`settle_awarded`'s job pass); then the next pass gets here.
    }
    let mut refreshed = false;
    loop {
        let turns = match context.store.session_turns(job_id) {
            Ok(turns) => turns,
            Err(error) => {
                crate::opline!("buyer: delivery watcher could not read session {job_id} ({error})");
                return;
            }
        };
        let Some(next) = next_unsettled_turn(&turns).cloned() else {
            return;
        };
        if next.state == "sent" && !refreshed {
            refreshed = true;
            // In flight: read the relay only on a result naming this job, or while the turn's
            // deadline (plus grace) has not long passed, so an abandoned turn costs no relay read
            // every minute forever.
            if wake.is_none()
                && now_unix() > next.deadline_unix as i64 + SENT_TURN_REFRESH_GRACE_SECS
            {
                return;
            }
            if refresh_deliveries(context, job_id).await {
                continue;
            }
            return;
        }
        if next.state != "delivered" || !turn_funds_held(context, &next) {
            return;
        }
        // A failed or timed-out turn review is not retried from this background sweep (no unbounded
        // paid reviewer calls); `collect turn=<n>` retries it explicitly. A newer result from the
        // awarded seller for this follow-up replaces the held one, exactly as on turn 1. A reviewer
        // throttle is retried here with a backoff, exactly as on turn 1.
        let held = match settlement::turn_review_hold(context, job_id, &next.followup_id) {
            Ok(Some(status)) => {
                let replacement = wake.is_some_and(|event| {
                    event.kind == nostr_sdk::Kind::Custom(crate::kinds::JOB_RESULT_KIND)
                        && event.id.to_hex() != status.subject.event
                        && replies_to(event, &next.followup_id)
                        && context
                            .store
                            .award_record(job_id)
                            .ok()
                            .flatten()
                            .is_some_and(|award| {
                                // RC3-02: a replacement counts only from a VERIFIED author.
                                job_lifecycle::verified_author_hex(event)
                                    .is_some_and(|author| author == award.seller_pubkey)
                            })
                });
                // Only look here; the try is taken under the money lock (as on turn 1).
                if !replacement && !settlement::throttle_retry_due(context, &status) {
                    return;
                }
                Some((
                    settlement::HoldSeen::of(&status),
                    (!replacement).then_some(status),
                ))
            }
            Err(error) => {
                crate::opline!("buyer: {job_id} turn {}: {error}", next.turn);
                return;
            }
            Ok(None) => None,
        };
        // Serialize with `collect`, `reply`, award and reconcile, then re-read: a `collect` that
        // won the lock may already have settled this turn, and it must not be paid again; or it
        // re-ran the review into a new hold, which this sweep must not review again past.
        let guard = context.money_lock.lock().await;
        let hold_now = settlement::turn_review_hold(context, job_id, &next.followup_id);
        let still_held = matches!(hold_now, Ok(Some(_)));
        if !settlement::hold_unchanged(hold_now, held.as_ref().map(|(seen, _)| seen)) {
            return;
        }
        let current = match context.store.turn(&next.followup_id) {
            Ok(Some(current)) => current,
            _ => return,
        };
        if current.state == "collected" {
            drop(guard);
            continue;
        }
        if current.state != "delivered" || !turn_funds_held(context, &current) {
            return;
        }
        // A try is spent only on a hold that is still there: a `collect` that cleared it (the
        // review passed) leaves nothing to retry.
        if let (true, Some((_, Some(status)))) = (still_held, &held) {
            let Some(attempt) = settlement::take_throttle_retry(context, status) else {
                return;
            };
            crate::opline!(
                "buyer: delivery watcher retrying the delivery review of {job_id} turn {} after a reviewer throttle (try {attempt} of {})",
                current.turn,
                settlement::THROTTLE_RETRY_DELAYS_SECS.len()
            );
        }
        let settled = settle_turn_locked(context, &current, &guard, pay).await;
        drop(guard);
        // `get_job.settlement` reads this per follow-up: a refusal shows `failed`, success clears it.
        settlement::note_refusal(
            context,
            &current.followup_id,
            settled.as_ref().err().cloned(),
        );
        match settled {
            Ok(outcome) => crate::opline!(
                "buyer: delivery watcher settled session {job_id} turn {} — {} for commit {} ({} \
                 file(s); agent={})",
                current.turn,
                settled_payment_line(&outcome.pay),
                outcome.commit_oid,
                outcome.files.len(),
                log_safe_agent(outcome.agent_used.as_deref())
            ),
            Err(error) => {
                crate::opline!(
                    "buyer: delivery watcher could not settle session {job_id} turn {}: {error}",
                    current.turn
                );
                return;
            }
        }
    }
}

/// A seller FEEDBACK that names one of our turns (`["e", followup, "", "reply"]`): a refused or
/// failed turn frees its reservation and its number; `session_expired` also ends the session.
/// Author-gated on the awarded seller. Returns true when the event named a turn.
pub(super) async fn on_turn_feedback(context: &BuyerContext, event: &nostr_sdk::Event) -> bool {
    if !context.home.config.sessions.enabled() {
        return false;
    }
    let tag = |name: &str| {
        event.tags.iter().find_map(|t| {
            let p = t.as_slice();
            (p.first().map(String::as_str) == Some(name))
                .then(|| p.get(1).cloned())
                .flatten()
        })
    };
    let Some(followup) = event.tags.iter().find_map(|t| {
        let p = t.as_slice();
        (p.first().map(String::as_str) == Some("e")
            && p.get(3).map(String::as_str) == Some("reply"))
        .then(|| p.get(1).cloned())
        .flatten()
    }) else {
        return false;
    };
    let Ok(Some(turn)) = context.store.turn(&followup) else {
        return false;
    };
    // RC3-02: authorize the turn release on a VERIFIED author only (`None` never releases).
    let verified = job_lifecycle::verified_author_hex(event);
    let seller_ok = matches!(
        (context.store.award_record(&turn.job_id), verified.as_deref()),
        (Ok(Some(a)), Some(author)) if a.seller_pubkey == author
    );
    let failure = matches!(tag("status").as_deref(), Some("error" | "refusal"));
    if !seller_ok
        || !failure
        || !job_lifecycle::event_references_job(event, &turn.job_id)
        || !live(&turn)
        || turn.state == "collected"
    {
        return true;
    }
    // Why, as the seller said it, for `get_job`, the swarm engine and the line below. Read before the
    // money lock (a private job's text is a relay read) and saved with the refusal under it, so no
    // reader sees the turn refused without its reason.
    let failure = super::seller_failure::read(context, &turn.job_id, event).await;
    let guard = context.money_lock.lock().await;
    // Re-read under the lock: the turn may have been collected (paid), or refused by another copy of
    // this feedback, meanwhile. A paid turn is never turned into a refusal.
    if !matches!(context.store.turn(&followup), Ok(Some(t)) if live(&t) && t.state != "collected") {
        return true;
    }
    let now = now_unix();
    // Session end first, then the failure, then the refusal: a reader without the lock that sees the
    // turn refused also sees its reason and whether the seller ended the session.
    let expired =
        tag("reason_code").as_deref() == Some(crate::gateway::ReasonCode::SessionExpired.as_str());
    if expired {
        let _ = context.store.expire_session(&turn.job_id, now);
    }
    super::seller_failure::save(&context.store, &followup, &turn.job_id, &failure, now);
    let _ = context
        .store
        .set_turn_state(&followup, "refused", None, now);
    let _ = context.store.release(&followup, now);
    drop(guard);
    crate::opline!(
        "buyer: session {} turn {} refused by the seller{} ({}); reservation released",
        turn.job_id,
        turn.turn,
        if expired { " (session expired)" } else { "" },
        super::seller_failure::describe(&failure, Some(&followup))
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn store() -> (tempfile::TempDir, BuyerStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = BuyerStore::open(dir.path().join("buyer.sqlite")).unwrap();
        (dir, store)
    }
    fn ready() -> Facts {
        Facts {
            claim_session: true,
            turn1_delivered: true,
            turn1_collected: true,
            turn1_result: Some("r1".into()),
            ..Facts::default()
        }
    }
    const MONEY: Money = Money {
        price: 100,
        per_job_cap: 1000,
        committed: 100,
        cap: 1000,
        live: true,
    };

    /// Failure test 4: over the session cap, over the per-job cap, or with an uncollected turn,
    /// `reply` refuses with nothing signed, nothing reserved, nothing published.
    #[tokio::test]
    async fn refused_reply_signs_reserves_and_publishes_nothing() {
        let mut uncollected = ready();
        uncollected.turn1_collected = false;
        let mut no_session = ready();
        no_session.claim_session = false;
        let cases = [
            (ready(), Money { cap: 150, ..MONEY }, "session cap"),
            (
                ready(),
                Money {
                    per_job_cap: 50,
                    ..MONEY
                },
                "per-job cap",
            ),
            (uncollected, MONEY, "could not settle automatically"),
            (no_session, MONEY, "does not support sessions"),
            (
                ready(),
                Money {
                    live: false,
                    ..MONEY
                },
                "closed or expired",
            ),
        ];
        for (facts, money, why) in cases {
            let (_dir, store) = store();
            let touched = Cell::new(0);
            let error = advance(
                &store,
                "job",
                &facts,
                money,
                99,
                1,
                |_, _| {
                    touched.set(touched.get() + 1);
                    Ok(("f".into(), "{}".into()))
                },
                |_| {
                    touched.set(touched.get() + 1);
                    async { Ok(()) }
                },
                |_| {
                    touched.set(touched.get() + 1);
                    async { Ok(()) }
                },
            )
            .await
            .unwrap_err();
            assert!(error.contains(why), "{why}: {error}");
            assert_eq!(
                touched.get(),
                0,
                "{why}: something was signed, reserved or published"
            );
            assert!(store.session_turns("job").unwrap().is_empty());
            assert!(store.reservation("f").unwrap().is_none());
        }
    }

    /// The order is sign → persist → reserve → publish; a refused reservation frees the turn
    /// number and publishes nothing; a failed publish leaves the SAME bytes for the retry.
    #[tokio::test]
    async fn reply_persists_before_reserving_and_resends_the_same_bytes() {
        let (_dir, store) = store();
        let published = std::cell::RefCell::new(Vec::new());
        let error = advance(
            &store,
            "job",
            &ready(),
            MONEY,
            99,
            1,
            |turn, prev| {
                assert_eq!((turn, prev), (2, "r1"));
                Ok(("f1".into(), "bytes-1".into()))
            },
            |_| async { Err("200 sat exceeds available 0 sat".to_owned()) },
            |row: BuyerTurn| {
                published.borrow_mut().push(row.event_json);
                async { Ok(()) }
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("exceeds available"));
        assert!(published.borrow().is_empty());
        assert_eq!(store.turn("f1").unwrap().unwrap().state, "refused");

        let mut facts = ready();
        facts.turns = store.session_turns("job").unwrap();
        let error = advance(
            &store,
            "job",
            &facts,
            MONEY,
            99,
            2,
            |turn, _| {
                assert_eq!(turn, 2, "a refused turn frees its number");
                Ok(("f2".into(), "bytes-2".into()))
            },
            |_| async { Ok(()) },
            |_| async { Err("relay down".to_owned()) },
        )
        .await
        .unwrap_err();
        assert!(error.contains("relay down"));
        assert_eq!(store.turn("f2").unwrap().unwrap().state, "pending");

        facts.turns = store.session_turns("job").unwrap();
        let row = advance(
            &store,
            "job",
            &facts,
            Money {
                committed: 200,
                cap: 200,
                ..MONEY
            },
            99,
            3,
            |_, _| panic!("a pending turn is re-sent, never re-signed"),
            |_| async { Ok(()) },
            |row: BuyerTurn| {
                published.borrow_mut().push(row.event_json);
                async { Ok(()) }
            },
        )
        .await
        .unwrap();
        assert_eq!((row.followup_id.as_str(), row.turn), ("f2", 2));
        assert_eq!(published.borrow().as_slice(), ["bytes-2"]);
        assert_eq!(store.turn("f2").unwrap().unwrap().state, "sent");
    }

    #[test]
    fn progress_tracks_the_newest_live_turn() {
        let turn = |id: &str, n: u32, state: &str, result: Option<&str>| BuyerTurn {
            followup_id: id.into(),
            job_id: "job".into(),
            turn: n,
            event_json: String::new(),
            amount_sats: 1,
            deadline_unix: 9,
            result_id: result.map(str::to_owned),
            state: state.into(),
        };
        let mut f = ready();
        f.turn1_delivered = false;
        assert!(progress(&f).in_flight, "turn 1 still running");
        let mut f = ready();
        f.turns = vec![
            turn("a", 2, "collected", Some("r2")),
            turn("b", 3, "no_response", None),
        ];
        assert_eq!(
            progress(&f).next,
            Some(Next::New {
                turn: 3,
                prev_result: "r2".into()
            })
        );
        f.turns.push(turn("c", 3, "sent", None));
        assert!(progress(&f).in_flight);
        f.delivered.insert("c".into(), "r3".into());
        assert_eq!(progress(&f).uncollected, Some(3));
    }

    /// rc2 sweep: the seller refused turn 3 (`no_sentinel`) and published no result. The view must
    /// not borrow turn 1's (or turn 2's) result and call turn 3 `done`.
    #[test]
    fn a_turn_without_a_result_is_never_done() {
        let turn = |id: &str, n: u32, state: &str, result: Option<&str>| BuyerTurn {
            followup_id: id.into(),
            job_id: "job".into(),
            turn: n,
            event_json: String::new(),
            amount_sats: 1,
            deadline_unix: 9,
            result_id: result.map(str::to_owned),
            state: state.into(),
        };
        let mut f = ready();
        f.turn1_result = Some("r1".into());
        f.turns = vec![
            turn("a", 2, "collected", Some("r2")),
            turn("b", 3, "refused", None),
        ];
        f.delivered.insert("a".into(), "r2".into());
        let current = current_turn(&f);
        assert_eq!(
            current,
            CurrentTurn {
                turn: 3,
                followup_state: Some("refused".into()),
                result_id: None
            }
        );
        assert_eq!(
            turn_status_for(current.followup_state.as_deref(), None),
            "refused"
        );
        // In flight, deadline passed, and the plain pending cases.
        for (state, want) in [
            ("sent", "pending"),
            ("pending", "pending"),
            ("no_response", "no_response"),
        ] {
            f.turns[1].state = state.into();
            let current = current_turn(&f);
            assert_eq!(current.result_id, None);
            assert_eq!(
                turn_status_for(current.followup_state.as_deref(), None),
                want
            );
        }
        // Delivered: the result's own tag, and absent ⇒ done applies to that result.
        f.turns[1].state = "delivered".into();
        f.delivered.insert("b".into(), "r3".into());
        assert_eq!(current_turn(&f).result_id.as_deref(), Some("r3"));
        let mut tags = job_lifecycle::ResultSession::default();
        assert_eq!(turn_status_for(Some("delivered"), Some(&tags)), "done");
        tags.turn_status = Some("needs_input".into());
        assert_eq!(
            turn_status_for(Some("delivered"), Some(&tags)),
            "needs_input"
        );
        // A collected turn whose result aged out of the relay view keeps its stored result id.
        f.delivered.remove("b");
        f.turns[1].state = "collected".into();
        f.turns[1].result_id = Some("r3".into());
        assert_eq!(current_turn(&f).result_id.as_deref(), Some("r3"));
        // Turn 1 with no follow-up yet: its own result, or pending before it lands.
        let mut f = ready();
        f.turn1_result = None;
        let current = current_turn(&f);
        assert_eq!((current.turn, current.result_id), (1, None));
        assert_eq!(turn_status_for(None, None), "pending");
    }

    /// `no_response` (§10): a turn past its deadline with no result is released; a delivered one
    /// past its deadline is kept for collect.
    #[test]
    fn deadline_without_result_releases_the_turn() {
        let (_dir, store) = store();
        for (id, n) in [("late", 2), ("done", 3)] {
            store.put_turn(id, "job", n, "{}", 10, 5, 1).unwrap();
            store.set_turn_state(id, "sent", None, 1).unwrap();
            store
                .reserve_at(id, 10, &reservations::MintCeiling::pooled(100), 1)
                .unwrap();
        }
        let mut facts = ready();
        facts.turns = store.session_turns("job").unwrap();
        facts.delivered.insert("done".into(), "r".into());
        let lock = tokio::sync::Mutex::new(());
        let guard = lock.try_lock().unwrap();
        sweep_no_response(&store, &facts, 6, &guard);
        assert_eq!(store.turn("late").unwrap().unwrap().state, "no_response");
        assert!(matches!(
            store.reservation("late").unwrap(),
            Some((reservations::ReservationState::Released, _))
        ));
        assert!(matches!(
            store.reservation("done").unwrap(),
            Some((reservations::ReservationState::Reserved, _))
        ));
    }

    /// A turn is released only when the relay read the facts came from began at or after its
    /// deadline (`seen_at`), whatever the clock says now; and never once the store moved it on
    /// since those facts were read (a delivery recorded outside the money lock).
    #[test]
    fn a_turn_is_released_only_by_a_read_after_its_deadline_and_only_while_still_waiting() {
        let (_dir, store) = store();
        let reserved = |id: &str| {
            matches!(
                store.reservation(id).unwrap(),
                Some((reservations::ReservationState::Reserved, _))
            )
        };
        for (id, n) in [("t", 2), ("raced", 3)] {
            store.put_turn(id, "job", n, "{}", 10, 100, 1).unwrap();
            store.set_turn_state(id, "sent", None, 1).unwrap();
            store
                .reserve_at(id, 10, &reservations::MintCeiling::pooled(100), 1)
                .unwrap();
        }
        let mut facts = ready();
        facts.turns = store.session_turns("job").unwrap();
        let lock = tokio::sync::Mutex::new(());
        let guard = lock.try_lock().unwrap();
        // Read before the deadline, judged after it: kept.
        sweep_no_response_seen_at(&store, &facts, 99, 110, &guard);
        assert_eq!(store.turn("t").unwrap().unwrap().state, "sent");
        assert!(reserved("t"));
        // A delivery recorded since the facts were read: the stale "sent" in facts must not win.
        assert!(store.mark_turn_delivered("raced", "r", 105).unwrap());
        sweep_no_response_seen_at(&store, &facts, 100, 110, &guard);
        assert_eq!(store.turn("t").unwrap().unwrap().state, "no_response");
        assert!(!reserved("t"), "released");
        let raced = store.turn("raced").unwrap().unwrap();
        assert_eq!(
            (raced.state.as_str(), raced.result_id.as_deref()),
            ("delivered", Some("r"))
        );
        assert!(reserved("raced"), "a delivered turn keeps its reservation");
    }
}
