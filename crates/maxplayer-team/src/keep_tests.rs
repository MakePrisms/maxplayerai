//! `inbox --keep` and `--ack` (docs/specs/shipped-team-listener.md §2, §4).
use super::*;
use serde_json::{Value, json};

fn kept(h: &Home) -> Vec<Value> {
    h.keep_inbox_of(None, Ok).unwrap().as_array().unwrap().clone()
}
fn plain(h: &Home) -> Vec<Value> {
    h.take_inbox(|rows| h.entries_json(rows)).unwrap().as_array().unwrap().clone()
}
/// Each row's (ack, again), in order.
fn marks(rows: &[Value]) -> Vec<(String, bool)> {
    rows.iter().map(|r| (r["ack"].as_str().unwrap().to_owned(), r["again"].as_bool().unwrap())).collect()
}
fn unreviewed(dir: &Path) -> Home {
    let mut h = home(dir, "ws://127.0.0.1:9");
    h.config.review.team_message = false;
    h
}
/// Store a verdict for `s`: it reads as delivered (or refused) from now on.
fn decide(h: &Home, reviewer: &Keys, s: &Stored, unsafe_p: f64) {
    let subject = review::Request::message(s.event.clone()).unwrap().subject;
    let _l = h.lock().unwrap();
    h.append(&Stored { verdict: Some(signed_verdict(reviewer, &subject, unsafe_p)), ..s.clone() }).unwrap();
}

/// `--keep` marks nothing shown and changes no plain row: the later plain `inbox` returns the same
/// rows without the two extra fields.
#[test]
fn keep_returns_the_same_rows_each_time_and_marks_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let h = unreviewed(dir.path());
    join_crew(&h);
    let friend = Keys::generate();
    let (a, b) = (stored_msg(&h, &friend, vec![], "one"), stored_msg(&h, &friend, vec![], "two"));
    stored_msg(&h, &h.keys, vec![], "my own");
    let (a, b) = (a.event.id.to_hex(), b.event.id.to_hex());

    assert_eq!(marks(&kept(&h)), [(a.clone(), false), (b.clone(), false)], "never this home's own message");
    let mut again = kept(&h);
    assert_eq!(marks(&again), [(a, true), (b, true)]);
    assert!(h.load().unwrap().read.is_empty(), "nothing is marked shown");

    let rows = plain(&h);
    for row in &mut again {
        row.as_object_mut().unwrap().retain(|k, _| k != "ack" && k != "again");
    }
    assert_eq!(rows, again, "plain inbox: the same rows, without ack and again");
    let state = h.load().unwrap();
    assert!(state.kept.is_empty() && state.read.len() == 2, "plain inbox marks them and forgets they were kept");
    assert!(kept(&h).is_empty() && plain(&h).is_empty());
}

/// A run that dies between reading and acking: a new process gets the rows back marked `again`, and
/// a message that arrived meanwhile is not.
#[test]
fn rows_not_acked_come_back_in_a_new_process_marked_again() {
    let dir = tempfile::tempdir().unwrap();
    let friend = Keys::generate();
    let (a, b) = {
        let h = unreviewed(dir.path());
        join_crew(&h);
        let (a, b) = (stored_msg(&h, &friend, vec![], "one"), stored_msg(&h, &friend, vec![], "two"));
        kept(&h);
        (a.event.id.to_hex(), b.event.id.to_hex())
    };
    let h = unreviewed(dir.path());
    let c = stored_msg(&h, &friend, vec![], "three").event.id.to_hex();
    assert_eq!(h.ack(&[&a]).unwrap(), Acked { acked: vec![a.clone()], already: vec![] });
    assert_eq!(h.load().unwrap().kept, [b.clone()].into(), "an acked key is no longer kept");
    assert_eq!(marks(&kept(&h)), [(b.clone(), true), (c.clone(), false)]);
    assert_eq!(h.load().unwrap().kept, [b, c].into());
}

#[test]
fn ack_checks_every_key_before_it_marks_any() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), "ws://127.0.0.1:9");
    let reviewer = reviewed(&mut h);
    join_crew(&h);
    let friend = Keys::generate();
    let open = stored_msg(&h, &friend, vec![], "fine");
    decide(&h, &reviewer, &open, 0.0);
    let (open, waiting) = (open.event.id.to_hex(), stored_msg(&h, &friend, vec![], "waiting").event.id.to_hex());
    let mine = stored_msg(&h, &h.keys, vec![], "my own").event.id.to_hex();
    assert_eq!(marks(&kept(&h)), [(open.clone(), false), (format!("{waiting}:pending"), false)]);

    let before = serde_json::to_value(h.load().unwrap()).unwrap();
    for bad in [
        "ab".repeat(32),
        String::new(),
        mine.clone(),
        format!("{mine}:pending"),
        open.to_uppercase(),
        open[..12].to_owned(),
        format!("{open}:"),
        format!("{waiting}:pendng"),
        format!("{waiting}:pending:x"),
        waiting.clone(),
    ] {
        let e = h.ack(&[&open, &bad]).expect_err(&bad).to_string();
        assert!(e.contains("nothing was marked"), "{e}");
        assert_eq!(serde_json::to_value(h.load().unwrap()).unwrap(), before, "{bad}: a refused call changes nothing");
    }
    assert!(h.ack(&[&waiting]).unwrap_err().to_string().contains(&format!("{waiting}:pending")), "names the key to use");

    // The same key twice counts once; a second call says it was already marked.
    assert_eq!(h.ack(&[&open, &open]).unwrap(), Acked { acked: vec![open.clone()], already: vec![] });
    let pending = format!("{waiting}:pending");
    assert_eq!(h.ack(&[&open, &pending]).unwrap(), Acked { acked: vec![pending], already: vec![open] });
    assert!(plain(&h).is_empty(), "plain inbox honours the ack");
}

/// Every state a message can be withheld in has a key `--ack` takes.
#[test]
fn every_withheld_state_can_be_acked() {
    let dir = tempfile::tempdir().unwrap();
    let h = home(dir.path(), "ws://127.0.0.1:9");
    join_crew(&h);
    let id = stored_msg(&h, &Keys::generate(), vec![], "hi").event.id.to_hex();
    for state in ["pending", "refused", "error", "invalid", "config_error", "invalid_verdict"] {
        let key = format!("{id}:{state}");
        assert_eq!(h.ack(&[&key]).unwrap().acked, [key], "taken although the message is pending now");
    }
}

/// A withheld row kept (or acked) and delivered later comes back once with its text, as a new row,
/// and its old key does not stay in `kept`.
#[test]
fn a_kept_row_that_changes_state_is_a_new_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), "ws://127.0.0.1:9");
    let reviewer = reviewed(&mut h);
    join_crew(&h);
    let friend = Keys::generate();
    let (kept_only, acked, taken) =
        (stored_msg(&h, &friend, vec![], "one"), stored_msg(&h, &friend, vec![], "two"), stored_msg(&h, &friend, vec![], "three"));
    let id = |s: &Stored| s.event.id.to_hex();
    assert_eq!(kept(&h).len(), 3);
    h.ack(&[&format!("{}:pending", id(&acked))]).unwrap();
    for s in [&kept_only, &acked] {
        decide(&h, &reviewer, s, 0.0);
    }
    let rows = kept(&h);
    assert_eq!(marks(&rows), [(id(&kept_only), false), (id(&acked), false), (format!("{}:pending", id(&taken)), true)]);
    assert_eq!((&rows[0]["text"], &rows[1]["text"]), (&json!("one"), &json!("two")));
    let now: BTreeSet<String> = [id(&kept_only), id(&acked), format!("{}:pending", id(&taken))].into();
    assert_eq!(h.load().unwrap().kept, now, "the old pending keys are gone");
    // Plain inbox drops an old key too.
    decide(&h, &reviewer, &taken, 0.0);
    assert_eq!(plain(&h).len(), 3);
    assert!(h.load().unwrap().kept.is_empty());
}

/// A call whose result nobody received (`render` fails, as `team_inbox` does past its cutoff)
/// records nothing, and a call limited to some teams leaves the others' kept keys alone.
#[test]
fn kept_follows_only_rows_that_were_returned() {
    let dir = tempfile::tempdir().unwrap();
    let h = unreviewed(dir.path());
    join_crew(&h);
    add_team(&h, "news", OTHER, false);
    let friend = Keys::generate();
    let here = stored_msg(&h, &friend, vec![], "for the crew").event.id.to_hex();
    let there = {
        let event = msg(&friend, vec![vec!["h", OTHER]], "for the news");
        let _l = h.lock().unwrap();
        h.append(&Stored { channel: OTHER.into(), event: event.clone(), verdict: None, error: None }).unwrap();
        event.id.to_hex()
    };
    assert!(h.keep_inbox_of(None, |_| Err::<(), _>("too late".into())).is_err());
    assert!(h.load().unwrap().kept.is_empty());

    let only = |channel: &str| BTreeSet::from([channel.to_owned()]);
    let rows = h.keep_inbox_of(Some(&only(CH)), Ok).unwrap();
    assert_eq!(marks(rows.as_array().unwrap()), [(here.clone(), false)]);
    assert_eq!(marks(&kept(&h)), [(here.clone(), true), (there, false)]);
    h.take_inbox_of(Some(&only(OTHER)), |rows| Ok(assert_eq!(rows.len(), 1))).unwrap();
    assert_eq!(h.load().unwrap().kept, [here].into(), "a plain inbox of another team keeps them");
}

/// Two runs ack one key at the same time: the lock orders them, so exactly one marks it.
#[test]
fn concurrent_acks_of_one_key_mark_it_once() {
    let dir = tempfile::tempdir().unwrap();
    let h = unreviewed(dir.path());
    join_crew(&h);
    let friend = Keys::generate();
    for round in 0..10 {
        let key = stored_msg(&h, &friend, vec![], &format!("round {round}")).event.id.to_hex();
        let start = std::sync::Barrier::new(2);
        let results: Vec<Acked> = std::thread::scope(|scope| {
            let runs: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        let h = unreviewed(dir.path());
                        start.wait();
                        h.ack(&[&key]).unwrap()
                    })
                })
                .collect();
            runs.into_iter().map(|run| run.join().unwrap()).collect()
        });
        assert_eq!(results.iter().map(|r| r.acked.len()).sum::<usize>(), 1, "{results:?}");
        assert_eq!(results.iter().map(|r| r.already.len()).sum::<usize>(), 1, "{results:?}");
    }
}

#[test]
fn a_state_file_without_kept_loads() {
    let state: State = serde_json::from_value(json!({"read": ["aa"]})).unwrap();
    assert!(state.kept.is_empty() && state.read.len() == 1);
}
