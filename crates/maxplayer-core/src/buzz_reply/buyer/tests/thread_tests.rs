use super::*;

#[test]
fn buzz_thread_requires_a_direct_signed_mention_of_the_same_root() {
    let f = Fixture::new();
    let s = &f.scope;
    let root = f.sign(f.draft(), f.now.as_secs()).id;
    let check = |q: &Event| {
        message_prompt(
            q,
            s.member,
            s.seller,
            s.channel,
            &s.handle,
            f.now,
            Some(root),
        )
        .map(str::to_owned)
    };
    let mut d = f.draft();
    let tag = |m: &str| TagSpec::new(["e", &root.to_hex(), "", m]);
    let sign = |draft| f.sign(draft, f.now.as_secs());
    assert!(check(&sign(d.clone())).is_err());
    d.tags.push(tag("root"));
    assert!(check(&sign(d.clone())).is_err());
    d.tags.push(tag("reply"));
    let valid = sign(d.clone());
    assert_eq!(check(&valid).unwrap(), "private question");
    assert!(f.admit(&valid).is_err());
    assert!(check(&builders::sign(&Keys::generate(), d.clone()).unwrap()).is_err());
    assert!(check(&f.sign(d.clone(), f.now.as_secs() - 61)).is_err());
    for extra in [
        tag("reply"),
        tag("root"),
        tag("mention"),
        TagSpec::new(["edit", "1"]),
    ] {
        let mut other = d.clone();
        other.tags.push(extra);
        assert!(check(&sign(other)).is_err());
    }
    for n in 0..4 {
        let mut other = d.clone();
        other.tags[n].0[1] = "55".repeat(32);
        assert!(check(&sign(other)).is_err());
    }
    d.tags.remove(2);
    let mut forged = sign(d);
    assert!(check(&forged).is_ok());
    forged.content.push('!');
    assert!(check(&forged).is_err());
}

pub(super) fn exercise(f: &Fixture, q: &Question, trade: &PrivateEvidence, policy: &Policy) {
    let s = &f.scope;
    let mut thread = q
        .thread(s, trade.offer.id, trade.result.id, "42", trade, policy)
        .unwrap();
    let mut d = f.draft();
    d.content = "@calc-lab explain that".into();
    d.tags
        .push(TagSpec::new(["e", &q.id().to_hex(), "", "reply"]));
    let next = f.sign(d, f.now.as_secs());
    let end = Timestamp::from(f.now.as_secs() + 600);
    let mut changed = s.clone();
    changed.generation = next.id;
    assert!(
        thread
            .prepare(&changed, &next, &f.buyer, policy, end)
            .is_err()
    );
    let pending = thread.prepare(s, &next, &f.buyer, policy, end).unwrap();
    let serialized = serde_json::to_string(pending.carrier()).unwrap();
    for hidden in ["explain that", &q.id().to_hex(), &next.id.to_hex()] {
        assert!(!serialized.contains(hidden));
    }
    assert_eq!(pending.content().body().text, "explain that");
    assert_eq!(
        pending.content().body().buzz_question_v1.as_ref().unwrap(),
        &serde_json::to_string(&next).unwrap()
    );
    let host = &policy.host;
    let id = trade.offer.id.to_hex();
    let answer = "six times seven";
    let mut body = carriers::prepare_content(
        &trade.offer,
        Some(&trade.claim),
        Some(&trade.award),
        &s.seller.to_hex(),
        &policy.service,
        ContentType::Answer,
        answer.into(),
        None,
        host,
    )
    .unwrap()
    .body()
    .clone();
    let binding = ReplyBinding {
        channel: s.channel,
        parent: q.id(),
        recipient: s.member,
        seller: s.seller,
        offer: trade.offer.id,
        turn: 2.try_into().unwrap(),
    };
    let reply = builders::sign(&f.seller, binding.draft(answer)).unwrap();
    body.buzz_reply_v1 = Some(serde_json::to_string(&reply).unwrap());
    let content = PreparedContent::new(body).unwrap();
    let mut draft = gateway::inline_result_draft(
        &id,
        &s.buyer.to_hex(),
        "text/markdown",
        0,
        &job_hash(&id).unwrap(),
        &"11".repeat(64),
        answer,
        &[],
    );
    crate::session::append_result_tags(
        &mut draft,
        Some(&pending.carrier().id.to_hex()),
        crate::session::TurnStatus::Done,
        false,
        None,
    );
    let result = builders::sign(
        &f.seller,
        carriers::project(
            &trade.offer,
            &draft,
            Some(&trade.award),
            Some(&content),
            host,
        )
        .unwrap(),
    )
    .unwrap();
    let rid = result.id;
    let second = PrivateEvidence {
        offer: trade.offer.clone(),
        claim: trade.claim.clone(),
        award: trade.award.clone(),
        result,
        task_envelope: trade.task_envelope.clone(),
        answer_envelope: Some(content.envelope().into()),
    };
    assert!(
        thread
            .advance(&changed, &pending, rid, answer, &second, policy)
            .is_err()
    );
    assert!(
        thread
            .advance(s, &pending, rid, "altered", &second, policy)
            .is_err()
    );
    assert!(
        thread
            .advance(s, &pending, trade.result.id, "42", trade, policy)
            .is_err()
    );
    assert_eq!(
        thread
            .advance(s, &pending, rid, answer, &second, policy)
            .unwrap(),
        reply
    );
    assert!(
        thread
            .advance(s, &pending, rid, answer, &second, policy)
            .is_err()
    );
}
