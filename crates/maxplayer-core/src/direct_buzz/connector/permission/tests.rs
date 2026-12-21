use super::*;
use serde_json::Value;

fn pin(relay: &Keys) -> Pin {
    Pin::hosted("test", Uuid::from_u128(1), relay.public_key()).unwrap()
}

fn response(p: &PendingLookup<'_>, relay: &Keys, patch: Value) -> Vec<u8> {
    let request = p.request.to_hex();
    let subject = p.subject.to_hex();
    let mut data = json!({
        "version":1, "scope":"public", "community_id":p.pin.community.to_string(),
        "host":"test.communities.buzz.xyz", "requester":p.requester.to_hex(),
        "subject":subject, "request_id":request, "types":["stream"], "complete":true,
        "channels":[{"id":ROOM,"role":"member","channel_type":"stream",
            "visibility":"open","archived":false}]
    });
    // Encode independently of Channel's serde implementation.
    let canonical = format!(
        r#"["nip-cl-public-membership-v1","{}","{}",["stream"],[{{"id":"{}","role":"member","channel_type":"stream","visibility":"open","archived":false}}]]"#,
        p.pin.community, subject, ROOM
    );
    data["snapshot_id"] = json!(hex::encode(Sha256::digest(canonical.as_bytes())));
    data.as_object_mut()
        .unwrap()
        .extend(patch.as_object().unwrap().clone());
    let event = EventBuilder::new(Kind::from(39009u16), data.to_string())
        .custom_created_at(Timestamp::from(p.start))
        .tags([
            Tag::parse(["d", &request]).unwrap(),
            Tag::parse(["p", &subject]).unwrap(),
        ])
        .sign_with_keys(relay)
        .unwrap();
    serde_json::to_vec(&json!({"membership_public":1,"event":event})).unwrap()
}

#[test]
fn signed_projection_correlates_once_to_exact_buyer_event() {
    let lab = Lab::new();
    let relay = Keys::generate();
    let pin = pin(&relay);
    let event = lab.mention("first", None);
    let now = event.created_at.as_secs();
    let begin = |e| pin.begin(&lab.stream, lab.buyer.public_key(), e, now);
    let (pending, auth, body) = begin(&event).unwrap();
    let signed = auth.sign_with_keys(&lab.seller).unwrap();
    signed.verify().unwrap();
    assert_eq!(signed.id, pending.request);
    assert_eq!(signed.kind, Kind::HttpAuth);
    let tags: Vec<_> = signed.tags.iter().map(|t| t.as_slice()).collect();
    assert_eq!(tags[0], ["u", "https://test.communities.buzz.xyz/query"]);
    assert_eq!(tags[2][1], hex::encode(Sha256::digest(body.as_bytes())));
    assert_eq!(tags[4][1], event.id.to_hex());
    let bytes = response(&pending, &relay, json!({}));
    assert_eq!(pending.finish(&bytes, now), Some(event.id));
    assert!(begin(&event).unwrap().0.finish(&bytes, now).is_none());
    let other = lab.mention("second", None);
    let other_now = other.created_at.as_secs();
    assert!(pin
        .begin(&lab.stream, lab.buyer.public_key(), &other, other_now)
        .unwrap()
        .0
        .finish(&bytes, other_now)
        .is_none());
    assert!(pin
        .begin(&lab.stream, relay.public_key(), &event, now)
        .is_none());
    assert!(pin
        .begin(&lab.stream, lab.buyer.public_key(), &event, now + 121)
        .is_none());
    let mut forged = event.clone();
    forged.content.push('!');
    assert!(begin(&forged).is_none());
}

#[test]
fn no_seller_attestation_stale_or_wrong_scope() {
    let lab = Lab::new();
    let relay = Keys::generate();
    let pin = pin(&relay);
    let event = lab.mention("first", None);
    let now = event.created_at.as_secs();
    let begin = || {
        pin.begin(&lab.stream, lab.buyer.public_key(), &event, now)
            .unwrap()
            .0
    };
    for patch in [
        json!({"host":"other.communities.buzz.xyz"}),
        json!({"community_id":ROOM}),
        json!({"subject": lab.seller.public_key().to_hex()}),
        json!({"requester": lab.buyer.public_key().to_hex()}),
        json!({"scope":"self"}),
        json!({"types":["forum"]}),
        json!({"complete":false}),
        json!({"snapshot_id":"bad"}),
        json!({"request_id":"bad"}),
    ] {
        let p = begin();
        let bytes = response(&p, &relay, patch);
        assert!(p.finish(&bytes, now).is_none());
    }
    let p = begin();
    let bytes = response(&p, &lab.seller, json!({}));
    assert!(p.finish(&bytes, now).is_none());
    let p = begin();
    let bytes = response(&p, &relay, json!({}));
    assert!(p.finish(&bytes, now + 31).is_none());
    let mut p = begin();
    let bytes = response(&p, &relay, json!({}));
    p.room = Uuid::from_u128(2);
    assert!(p.finish(&bytes, now).is_none());
}
