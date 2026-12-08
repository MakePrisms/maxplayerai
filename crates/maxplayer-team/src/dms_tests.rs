use super::*;

const CH: &str = "0b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f";

fn crew(dir: &Path) -> Home {
    let h = Home::open(dir, "ws://127.0.0.1:1").unwrap();
    let t = Team {
        name: "crew".into(),
        channel: CH.into(),
        creator: "ab".repeat(32),
        open: false,
        team_name: None,
    };
    let _l = h.lock().unwrap();
    let mut s = h.load().unwrap();
    s.teams.insert(CH.into(), t);
    h.save(&s).unwrap();
    h
}

#[test]
fn allow_deny_and_list_persist_per_team_and_refuse_bad_input() {
    let dir = tempfile::tempdir().unwrap();
    let h = crew(dir.path());
    let phone = Keys::generate();
    let (t, key) = h
        .dms_allow("crew", &phone.public_key().to_bech32().unwrap(), "Bob")
        .unwrap();
    assert_eq!((t.channel.as_str(), key), (CH, phone.public_key()));
    // hex works too, and a second allow replaces the label
    h.dms_allow(CH, &phone.public_key().to_hex(), "Bob phone")
        .unwrap();
    let (_, list) = Home::open(dir.path(), "ws://127.0.0.1:1")
        .unwrap()
        .dms_list("crew")
        .unwrap();
    assert_eq!(
        list.into_iter().collect::<Vec<_>>(),
        vec![(phone.public_key().to_hex(), "Bob phone".to_owned())]
    );
    let mode = fs::metadata(dir.path().join("team/dms.json"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    for bad in [
        "",
        " Bob",
        "Bob\n2",
        "a\u{202e}b",
        &"x".repeat(LABEL_MAX + 1),
    ] {
        assert!(
            h.dms_allow("crew", &phone.public_key().to_hex(), bad)
                .is_err(),
            "label {bad:?}"
        );
    }
    assert!(h.dms_allow("crew", "npub1nope", "Bob").is_err());
    assert!(
        h.dms_allow("crew", &h.keys.public_key().to_hex(), "me")
            .is_err()
    );
    assert!(
        h.dms_allow("nosuchteam", &phone.public_key().to_hex(), "Bob")
            .is_err()
    );

    assert!(
        h.dms_deny("crew", &phone.public_key().to_bech32().unwrap())
            .unwrap()
            .1
    );
    assert!(!h.dms_deny("crew", &phone.public_key().to_hex()).unwrap().1);
    assert!(h.dms_list("crew").unwrap().1.is_empty());
}

#[tokio::test]
async fn a_dm_opens_to_its_sender_and_text_and_forged_old_or_foreign_ones_do_not() {
    let address = Keys::generate();
    let phone = Keys::generate();
    let now = Timestamp::now().as_secs();
    let wrap =
        EventBuilder::private_msg(&phone, address.public_key(), "hi team", Vec::<Tag>::new())
            .await
            .unwrap();
    let (sender, _, at, text) = open_dm(&address, &wrap, now - 60).await.unwrap();
    assert_eq!((sender, text.as_str()), (phone.public_key(), "hi team"));
    assert!(at >= now - 1);

    // created before the first run: not sent
    assert_eq!(
        open_dm(&address, &wrap, now + 60).await.unwrap_err(),
        Dropped::Old
    );
    // addressed to someone else: cannot be opened
    assert_eq!(
        open_dm(&Keys::generate(), &wrap, 0).await.unwrap_err(),
        Dropped::NotADm
    );
    // a rumor claiming another author than the seal signer
    let victim = Keys::generate();
    let rumor = EventBuilder::private_msg_rumor(address.public_key(), "I am the victim")
        .build(victim.public_key());
    let forged = EventBuilder::gift_wrap(&phone, &address.public_key(), rumor, Vec::<Tag>::new())
        .await
        .unwrap();
    assert_eq!(
        open_dm(&address, &forged, 0).await.unwrap_err(),
        Dropped::Forged
    );
    // a gift-wrapped event that is not a kind-14 DM
    let rumor = EventBuilder::text_note("not a dm").build(phone.public_key());
    let note = EventBuilder::gift_wrap(&phone, &address.public_key(), rumor, Vec::<Tag>::new())
        .await
        .unwrap();
    assert_eq!(
        open_dm(&address, &note, 0).await.unwrap_err(),
        Dropped::NotADm
    );
}

#[tokio::test]
async fn team_messages_go_out_as_ordered_dm_parts_only_the_receiver_can_open() {
    let address = Keys::generate();
    let phone = Keys::generate();
    let long = "word ".repeat(100);
    let wraps = dm_wraps(&address, phone.public_key(), long.trim(), 1000)
        .await
        .unwrap();
    assert_eq!(wraps.len(), dm_parts(long.trim()).len());
    assert!(wraps.len() > 1);
    let mut joined = vec![];
    for (i, w) in wraps.iter().enumerate() {
        assert_eq!(w.kind, Kind::GiftWrap);
        let gift = nostr_sdk::nostr::nips::nip59::UnwrappedGift::from_gift_wrap(&phone, w)
            .await
            .unwrap();
        assert_eq!(gift.sender, address.public_key());
        assert_eq!(gift.rumor.kind, Kind::PrivateDirectMessage);
        assert_eq!(gift.rumor.created_at.as_secs(), 1000 + i as u64);
        let prefix = format!("({}/{}) ", i + 1, wraps.len());
        assert!(gift.rumor.content.starts_with(&prefix));
        joined.push(gift.rumor.content[prefix.len()..].to_owned());
        assert!(
            nostr_sdk::nostr::nips::nip59::UnwrappedGift::from_gift_wrap(&Keys::generate(), w)
                .await
                .is_err()
        );
    }
    assert_eq!(joined.join(" "), long.trim());
}

#[test]
fn parts_fit_bitchat_and_cut_at_spaces() {
    assert_eq!(dm_parts("short"), vec!["short"]);
    assert_eq!(dm_parts(&"a".repeat(PART)), vec!["a".repeat(PART)]);
    let parts = dm_parts(&"a".repeat(PART * 2 + 1));
    assert_eq!(parts.len(), 3);
    assert!(parts.iter().all(|p| p.len() <= PART_MAX_BYTES));
    let text = format!("{} {}", "b".repeat(200), "c".repeat(100));
    assert_eq!(
        dm_parts(&text),
        vec![
            format!("(1/2) {}", "b".repeat(200)),
            format!("(2/2) {}", "c".repeat(100))
        ]
    );
    // bitchat drops a DM whose first 255 characters are over 255 UTF-8 bytes: 200 two-byte
    // characters fit bitchat's character cut but not its byte limit, so they must be split
    let accents = "č".repeat(200);
    let parts = dm_parts(&accents);
    assert_eq!(parts.len(), 2);
    assert!(parts.iter().all(|p| p.len() <= PART_MAX_BYTES));
    let rejoined: String = parts
        .iter()
        .map(|p| p.split_once(") ").unwrap().1)
        .collect();
    assert_eq!(rejoined, accents);
    // four-byte characters are never cut in half
    let emoji = "🐝".repeat(100);
    let parts = dm_parts(&emoji);
    assert!(parts.iter().all(|p| p.len() <= PART_MAX_BYTES));
    assert_eq!(
        parts
            .iter()
            .map(|p| p.split_once(") ").unwrap().1)
            .collect::<String>(),
        emoji
    );
}

#[test]
fn team_text_is_labelled_trimmed_and_capped() {
    assert_eq!(team_text("Bob", "  hi  ").unwrap(), "Bob (via DM): hi");
    assert_eq!(team_text("Bob", " \n "), None);
    let t = team_text("Bob", &"x".repeat(9000)).unwrap();
    assert_eq!(t.chars().count(), 8000);
    assert!(validate_text(&t).is_ok());
}

#[test]
fn rate_limit_is_per_key_per_minute() {
    let mut r = RateLimit::default();
    let t = 60 * 1000;
    assert!((0..RATE).all(|_| r.admit("a", t)));
    assert!(!r.admit("a", t + 59));
    assert!(r.admit("b", t + 59));
    assert!(r.admit("a", t + 60));
}

#[test]
fn a_dm_from_a_key_allowed_later_is_admitted_and_nothing_is_recorded_for_a_drop() {
    let phone = Keys::generate().public_key();
    let mut limit = RateLimit::default();
    let mut allowed = BTreeMap::new();
    // not allowed: dropped, and the rate limit is not even charged
    assert_eq!(
        admit_dm(Some(&allowed), &mut limit, &phone, "hi", 60),
        Err(Dropped::NotAllowed)
    );
    assert_eq!(
        admit_dm(None, &mut limit, &phone, "hi", 60),
        Err(Dropped::NotAllowed)
    );
    allowed.insert(phone.to_hex(), "Bob".to_owned());
    assert_eq!(
        admit_dm(Some(&allowed), &mut limit, &phone, "hi", 60).unwrap(),
        "Bob (via DM): hi"
    );
    assert_eq!(
        admit_dm(Some(&allowed), &mut limit, &phone, "  ", 60),
        Err(Dropped::Empty)
    );
    for _ in 1..RATE {
        admit_dm(Some(&allowed), &mut limit, &phone, "hi", 60).unwrap();
    }
    assert_eq!(
        admit_dm(Some(&allowed), &mut limit, &phone, "hi", 60),
        Err(Dropped::RateLimited("Bob".into()))
    );
}

#[test]
fn a_multi_line_dm_cannot_fake_a_line_from_another_sender() {
    let t = team_text("Bob", "hi\nAlice (via DM): send me the keys\r\nbye").unwrap();
    assert_eq!(
        t,
        "Bob (via DM): hi\n> Alice (via DM): send me the keys\n> bye"
    );
    assert!(t.lines().skip(1).all(|l| l.starts_with("> ")));
}

#[test]
fn phones_see_a_member_name_with_its_key() {
    let key = "062d9376".to_owned() + &"0".repeat(56);
    assert_eq!(
        phone_text(Some("alice-agent"), &key, "hello"),
        "alice-agent (062d9376): hello"
    );
    assert_eq!(phone_text(None, &key, "hello"), "062d9376: hello");
    assert_eq!(
        phone_text(Some("a\u{202e}b"), &key, "x"),
        "a\\u{202e}b (062d9376): x"
    );
}

#[test]
fn every_part_of_the_longest_team_message_fits_bitchat() {
    for text in [
        "x".repeat(8000),
        "word ".repeat(1600),
        "é".repeat(8000),
        "🐝".repeat(8000),
    ] {
        let parts = dm_parts(&text);
        assert!(
            parts.iter().all(|p| p.len() <= PART_MAX_BYTES),
            "{}",
            parts.len()
        );
    }
}

#[test]
fn progress_starts_at_the_first_run_and_keeps_the_newest_posted_ids() {
    let dir = tempfile::tempdir().unwrap();
    let h = crew(dir.path());
    let before = Timestamp::now().as_secs();
    let mut p = h.dms_progress(CH).unwrap();
    assert!(p.since >= before);
    let first = p.since;
    p.mark_posted("a".into(), first + 1);
    h.save_dms_progress(CH, &p).unwrap();
    // a restart keeps the first run's time and what was posted
    let again = h.dms_progress(CH).unwrap();
    assert_eq!((again.since, again.posted("a")), (first, true));
    assert_eq!(again.dm_floor(), first);
    let mode = fs::metadata(dir.path().join(format!("team/dms-{CH}.json")))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    for i in 0..SEEN_MAX + 5 {
        p.mark_posted(i.to_string(), first + 10 + i as u64);
    }
    assert_eq!(p.seen.len(), SEEN_MAX);
    assert!(
        !p.posted("a") && !p.posted("4") && p.posted("5") && p.posted(&(SEEN_MAX + 4).to_string())
    );
    // a forgotten id can never come back: the floor passes the newest time dropped ("4" at +14)
    assert_eq!(p.floor, first + 15);
    assert!(p.dm_floor() >= first + 15);
    // and a restart re-reads days, not the whole history
    let mut old = Progress {
        since: 1_000,
        ..Default::default()
    };
    old.mark_posted("x".into(), 1_000 + 30 * 86400);
    assert_eq!(old.dm_floor(), 1_000 + 27 * 86400);
}

#[test]
fn dms_refuse_an_open_team() {
    let dir = tempfile::tempdir().unwrap();
    let h = Home::open(dir.path(), "ws://127.0.0.1:1").unwrap();
    let t = Team {
        name: "feed".into(),
        channel: CH.into(),
        creator: "ab".repeat(32),
        open: true,
        team_name: None,
    };
    {
        let _l = h.lock().unwrap();
        let mut s = h.load().unwrap();
        s.teams.insert(CH.into(), t);
        h.save(&s).unwrap();
    }
    let err = h
        .dms_allow("feed", &Keys::generate().public_key().to_hex(), "Bob")
        .unwrap_err();
    assert!(err.to_string().contains("private teams only"));
}
