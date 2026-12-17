use super::*;
use crate::{
    home::bootstrap,
    private_content::channel::ContentContext,
    receipt::{ReceiptPreimage, ReceiptProtocol, EXEC_METADATA_COMMITMENT_EMPTY},
    seller_node::{privacy, signer},
};

#[tokio::test]
async fn daemon_receipt_and_result_preserve_only_the_committed_buzz_answer() {
    let tmp = tempfile::tempdir().unwrap();
    let mut home = bootstrap(tmp.path()).unwrap();
    let cfg = &mut home.config.privacy;
    cfg.private_jobs = true;
    cfg.private_job_repos = true;
    cfg.private_content_v2 = true;
    cfg.git_base = Some("https://git.example/jobs/".into());
    cfg.service_pubkey = Some(Keys::generate().public_key().to_hex());
    let signer = signer::spawn(&home).unwrap();
    let seller = signer.public_key_hex().to_owned();
    let mut f = Fixture::new();
    let sign = async |draft: EventDraft| {
        let signed = signer
            .sign(draft, Timestamp::now().as_secs() as i64)
            .await
            .unwrap()
            .unwrap();
        serde_json::from_str::<Event>(&signed.json).unwrap()
    };
    f.scope.seller = PublicKey::from_hex(&seller).unwrap();
    f.beat = sign(crate::job_lifecycle::event_to_draft(&f.beat)).await;
    f.now = f.beat.created_at;
    let q = f.admit(&f.sign(f.draft(), f.now.as_secs())).unwrap();
    let s = &f.scope;
    let mut ctx = ContentContext::open(&home, &seller).unwrap();
    let policy = &ctx.policy;
    let prepared = q
        .prepare(
            s,
            &f.buyer,
            policy,
            &"31".repeat(32),
            Timestamp::from(f.now.as_secs() + 300),
        )
        .unwrap();
    let offer = prepared.event;
    let task = prepared.task.unwrap();
    let pin = (s.buyer.to_hex(), s.handle.clone());
    let start = offer.created_at.as_secs();
    let check =
        |t| crate::buzz_reply::route::binding(&offer, &task, policy, &seller, Some(&pin), t);
    assert!(check(start - 15).is_ok());
    assert!(check(start - 16).is_err());
    assert!(check(start + 301).is_err());
    let mut bad = task.body().clone();
    bad.revision = 1;
    bad.supersedes = Some("77".repeat(32));
    assert!(bad.validate().is_err());
    for (prompt, question) in [
        ("different", q.original.clone()),
        ("private question", format!(" {}", q.original)),
    ] {
        let request = crate::gateway::OfferDraft::new(
            prompt,
            "text/markdown",
            0,
            start + 300,
            seller.clone(),
        )
        .with_payment_mode(crate::gateway::PaymentMode::None)
        .accepting_delivery(["inline"]);
        let altered = builders::prepare_with_question(
            &f.buyer,
            &request,
            builders::OfferOptions {
                visibility: wire::Visibility::Private,
                category: wire::Output::Text,
                service: &policy.service,
                job_id: &"55".repeat(32),
                attachments: vec![],
                contribution: None,
            },
            &policy.host,
            Some(question),
        )
        .unwrap();
        assert!(crate::buzz_reply::route::binding(
            &altered.event,
            altered.task.as_ref().unwrap(),
            policy,
            &seller,
            Some(&pin),
            start
        )
        .is_err());
    }
    assert!(!serde_json::to_string(&offer)
        .unwrap()
        .contains(&q.id().to_hex()));
    let wrapped =
        crate::private_content::transport::wrap(&f.buyer, s.seller, task.envelope().into())
            .await
            .unwrap();
    let incoming = signer
        .unwrap_private_content(wrapped)
        .await
        .unwrap()
        .unwrap();
    ctx.stage(&incoming, f.now.as_secs()).unwrap();
    assert!(ctx.resolve_offer(&offer, f.now.as_secs()).is_err());
    home.config.privacy.buzz_buyer_pubkey = Some(Keys::generate().public_key().to_hex());
    home.config.privacy.buzz_handle = Some(s.handle.clone());
    let mut wrong = ContentContext::open(&home, &seller).unwrap();
    assert!(wrong.resolve_offer(&offer, f.now.as_secs()).is_err());
    home.config.privacy.buzz_buyer_pubkey = Some(s.buyer.to_hex());
    let mut ctx = ContentContext::open(&home, &seller).unwrap();
    let executable = ctx.resolve_offer(&offer, f.now.as_secs()).unwrap();
    assert_eq!(executable.offer.task, "private question");
    let policy = &ctx.policy;
    let id = offer.id.to_hex();
    let buyer = s.buyer.to_hex();
    let mut local = gateway::claim_draft(
        &id,
        &buyer,
        &seller,
        gateway::ClaimPayment::None,
        &["codex".into()],
        &crate::heartbeat::SeatCapability::default(),
    );
    local.tags.push(TagSpec::new(["session", "1"]));
    let claim = sign(carriers::project(&offer, &local, None, None, &policy.host).unwrap()).await;
    let local = gateway::award_draft(&id, &claim.id.to_hex(), &buyer, &seller);
    let award = builders::sign(
        &f.buyer,
        carriers::project(&offer, &local, None, None, &policy.host).unwrap(),
    )
    .unwrap();
    let body = carriers::prepare_content(
        &offer,
        Some(&claim),
        Some(&award),
        &seller,
        &policy.service,
        ContentType::Answer,
        "42".into(),
        None,
        &policy.host,
    )
    .unwrap()
    .body()
    .clone();
    ctx.select(&offer, &claim, &award).unwrap();
    let binding = ReplyBinding {
        channel: s.channel,
        parent: q.id(),
        recipient: s.member,
        seller: s.seller,
        offer: offer.id,
        turn: std::num::NonZeroU32::MIN,
    };
    drop(ctx);
    use crate::buzz_reply::route;
    let behind = Timestamp::from(start - 15);
    route::prepare_at(&home, &signer, &id, "42", behind)
        .await
        .unwrap();
    route::prepare_at(&home, &signer, &id, "42", behind)
        .await
        .unwrap();
    route::prepare(&home, &signer, &id, "42").await.unwrap();
    assert!(route::prepare(&home, &signer, &id, "other").await.is_err());
    let ctx = ContentContext::open(&home, &seller).unwrap();
    let signed = ctx
        .store
        .saved_intent(&format!("answer:{id}"))
        .unwrap()
        .unwrap();
    let reply: Event = serde_json::from_str(signed.body().buzz_reply_v1.as_ref().unwrap()).unwrap();
    assert_eq!(reply.created_at, offer.created_at);
    assert!(binding.verifies(&reply, "42", f.now, Timestamp::now()));
    drop(ctx);
    let mut receipt = ReceiptPreimage {
        protocol: ReceiptProtocol::V1,
        job_hash: String::new(),
        offer_id: id.clone(),
        amount: 0,
        unit: "sat".into(),
        buyer_pubkey: buyer.clone(),
        seller_pubkey: seller.clone(),
        delivery_integrity_hash: String::new(),
        delivery_kind: "inline".into(),
        exec_metadata_commitment: EXEC_METADATA_COMMITMENT_EMPTY.into(),
        creq_hash: None,
    };
    privacy::bind_receipt(&home, &seller, &id, &mut receipt, Some("42")).unwrap();
    assert_eq!(receipt.delivery_integrity_hash, signed.commitment());
    let sig = signer
        .sign_receipt_hash(receipt.digest_hex())
        .await
        .unwrap()
        .unwrap();
    let draft = gateway::inline_result_draft(
        &id,
        &buyer,
        "text/markdown",
        0,
        &receipt.job_hash,
        &sig,
        "42",
        &[],
    );
    let result = privacy::project(&home, &seller, &id, draft.clone(), None).unwrap();
    assert!(result.content.is_empty());
    let event = sign(result).await;
    assert_eq!(
        wire::validate_private(&event, &Policy::from_home(&home).unwrap().host)
            .unwrap()
            .get("content-commitment"),
        Some(signed.commitment())
    );
    privacy::record_publication(&home, &seller, &event).unwrap();
    let ctx = ContentContext::open(&home, &seller).unwrap();
    let copies = ctx.store.pending(&seller, 10).unwrap();
    let copy = copies.iter().find(|c| c.recipient == buyer).unwrap();
    assert!(copy.content.envelope() == signed.envelope());
    let encrypted = signer
        .wrap_private_content(copy.content.clone(), buyer)
        .await
        .unwrap()
        .unwrap();
    let opened = crate::private_content::transport::unwrap_content(&f.buyer, &encrypted)
        .await
        .unwrap();
    assert!(opened.envelope() == signed.envelope());
    let first = PrivateEvidence {
        offer: offer.clone(),
        claim: claim.clone(),
        award: award.clone(),
        result: event,
        task_envelope: Some(task.envelope().into()),
        answer_envelope: Some(opened.envelope().into()),
    };
    let mut thread = q
        .thread(s, offer.id, first.result.id, "42", &first, &ctx.policy)
        .unwrap();
    let mut follow = f.draft();
    follow.content = "@calc-lab explain".into();
    follow
        .tags
        .push(TagSpec::new(["e", &q.id().to_hex(), "", "reply"]));
    let pending = thread
        .prepare(
            s,
            &f.sign(follow, Timestamp::now().as_secs()),
            &f.buyer,
            &ctx.policy,
            Timestamp::from(start + 600),
        )
        .unwrap();
    let fid = pending.carrier().id.to_hex();
    let mut inbox = ContentContext::open(&home, &seller).unwrap();
    inbox
        .stage(pending.content(), Timestamp::now().as_secs())
        .unwrap();
    let received = inbox
        .accept_content(
            pending.carrier(),
            &offer,
            Some(&claim),
            Some(&award),
            None,
            Timestamp::now().as_secs(),
        )
        .unwrap();
    use crate::buzz_reply::turn;
    let validate = |inbox: &mut ContentContext, c: &PreparedContent| {
        turn::validate(
            &home,
            inbox,
            &offer,
            pending.carrier(),
            c,
            Timestamp::now().as_secs(),
        )
    };
    assert_eq!(
        validate(&mut inbox, &received).unwrap().unwrap().turn.get(),
        2
    );
    let mut altered = received.body().clone();
    altered.text = "different".into();
    assert!(validate(&mut inbox, &PreparedContent::new(altered).unwrap()).is_err());
    drop(inbox);
    let answer = "six times seven";
    assert!(turn::prepare(&home, &signer, &id, &fid, 3, answer)
        .await
        .is_err());
    for _ in 0..2 {
        turn::prepare(&home, &signer, &id, &fid, 2, answer)
            .await
            .unwrap();
    }
    assert!(turn::prepare(&home, &signer, &id, &fid, 2, "different")
        .await
        .is_err());
    let saved = ctx
        .store
        .saved_intent(&format!("answer:{fid}"))
        .unwrap()
        .unwrap();
    let mut second = receipt.clone();
    privacy::bind_receipt_keyed(&home, &seller, &id, &mut second, Some(answer), Some(&fid))
        .unwrap();
    assert_eq!(second.delivery_integrity_hash, saved.commitment());
    let sig = signer
        .sign_receipt_hash(second.digest_hex())
        .await
        .unwrap()
        .unwrap();
    let mut d = gateway::inline_result_draft(
        &id,
        &s.buyer.to_hex(),
        "text/markdown",
        0,
        &second.job_hash,
        &sig,
        answer,
        &[],
    );
    crate::session::append_result_tags(
        &mut d,
        Some(&fid),
        crate::session::TurnStatus::Done,
        false,
        None,
    );
    let result =
        sign(privacy::project_keyed(&home, &seller, &id, d, None, Some(&fid)).unwrap()).await;
    let next = PrivateEvidence {
        result,
        answer_envelope: Some(saved.envelope().into()),
        ..first
    };
    let verified = thread
        .advance(s, &pending, next.result.id, answer, &next, &ctx.policy)
        .unwrap();
    assert_eq!(verified.content, answer);
    let mut changed = draft;
    changed.content = "43".into();
    assert!(privacy::project(&home, &seller, &id, changed, None).is_err());
    assert!(privacy::bind_receipt(&home, &seller, &id, &mut receipt, Some("43")).is_err());
    let mut ordinary =
        crate::private_content::store::ContentStore::open(&tmp.path().join("plain.db")).unwrap();
    ordinary
        .prepare_once(&format!("answer:{id}"), body.clone())
        .unwrap();
    assert!(binding
        .prepare_private_answer(&signer, &mut ordinary, body, f.now)
        .await
        .is_err());
}
