//! Whole conversations against a small in-memory relay and a scripted seller.
use super::*;
use nostr_sdk::prelude::{EventBuilder, Filter, Keys, Kind, MatchEventOptions, Tag};
use std::cell::Cell;
use tokio::task::LocalSet;
use tokio_tungstenite::tungstenite::protocol::Role;

const ROOM: &str = "ecba5f2b-0300-4399-8f84-12143aade419";
const OTHER_ROOM: &str = "0b7e2f1c-66f4-4a55-9f1c-5f0b3c1f7a10";

fn signed(k: &Keys, kind: u16, text: &str, tags: &[&[&str]]) -> Event {
    EventBuilder::new(Kind::from(kind), text)
        .tags(tags.iter().map(|t| Tag::parse(t.iter().copied()).unwrap()))
        .sign_with_keys(k)
        .unwrap()
}

/// Stores events and pushes new ones to matching subscriptions, like a relay.
#[derive(Default)]
struct Relay {
    events: RefCell<Vec<Event>>,
    inbox: RefCell<Option<mpsc::UnboundedSender<Event>>>,
    /// Drop the connection when the seller posts, before storing (true) or acknowledging (false).
    drop_on_post: Cell<Option<bool>>,
    /// Refuse posts that start with this.
    refuse: Cell<Option<char>>,
}

impl Relay {
    fn post(&self, event: Event) -> Event {
        self.events.borrow_mut().push(event.clone());
        if let Some(tx) = &*self.inbox.borrow() {
            let _ = tx.send(event.clone());
        }
        event
    }

    async fn connection(self: Rc<Self>, socket: tokio::io::DuplexStream) {
        let mut ws = WebSocketStream::from_raw_socket(socket, Role::Server, None).await;
        let (tx, mut inbox) = mpsc::unbounded_channel();
        self.inbox.replace(Some(tx));
        let mut subs: BTreeMap<String, Filter> = BTreeMap::new();
        let matches = |f: &Filter, e: &Event| f.match_event(e, MatchEventOptions::default());
        loop {
            tokio::select! {
                Some(event) = inbox.recv() => {
                    for (id, filter) in &subs {
                        if matches(filter, &event) {
                            link::send(&mut ws, json!(["EVENT", id, event])).await.unwrap();
                        }
                    }
                }
                msg = link::receive(&mut ws) => {
                    let Ok(msg) = msg else { return };
                    match msg[0].as_str().unwrap() {
                        "REQ" => {
                            let id = msg[1].as_str().unwrap().to_owned();
                            let filter: Filter = serde_json::from_value(msg[2].clone()).unwrap();
                            let stored: Vec<_> =
                                self.events.borrow().iter().filter(|e| matches(&filter, e)).cloned().collect();
                            for e in stored {
                                link::send(&mut ws, json!(["EVENT", id, e])).await.unwrap();
                            }
                            link::send(&mut ws, json!(["EOSE", id])).await.unwrap();
                            subs.insert(id, filter);
                        }
                        "CLOSE" => {
                            subs.remove(msg[1].as_str().unwrap());
                            link::send(&mut ws, json!(["CLOSED", msg[1], ""])).await.unwrap();
                        }
                        "EVENT" => {
                            let e: Event = serde_json::from_value(msg[1].clone()).unwrap();
                            e.verify().unwrap();
                            let dropping = if e.kind.as_u16() == 9 { self.drop_on_post.take() } else { None };
                            if dropping == Some(true) {
                                return;
                            }
                            if self.refuse.get().is_some_and(|c| e.content.starts_with(c)) {
                                link::send(&mut ws, json!(["OK", e.id, false, ""])).await.unwrap();
                                continue;
                            }
                            if !self.events.borrow().iter().any(|old| old.id == e.id) {
                                self.events.borrow_mut().push(e.clone());
                            }
                            if dropping == Some(false) {
                                return;
                            }
                            link::send(&mut ws, json!(["OK", e.id, true, ""])).await.unwrap();
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

struct Seller {
    free: Rc<Cell<usize>>,
    draining: Cell<bool>,
    screens: RefCell<VecDeque<Screen>>,
    screened: RefCell<Vec<String>>,
    runs: RefCell<Vec<(String, String)>>,
    outcome: RefCell<VecDeque<std::result::Result<String, Failure>>>,
    /// When set, a run waits for a permit.
    gate: tokio::sync::Semaphore,
    picture: RefCell<Option<String>>,
}

struct Slot(Rc<Cell<usize>>);
impl Drop for Slot {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

#[async_trait::async_trait(?Send)]
impl Desk for Seller {
    fn draining(&self) -> bool {
        self.draining.get()
    }
    fn slot(&self) -> Option<Box<dyn Any>> {
        self.free.set(self.free.get().checked_sub(1)?);
        Some(Box::new(Slot(self.free.clone())))
    }
    async fn screen(&self, event: Event) -> Screen {
        self.screened.borrow_mut().push(event.content);
        self.screens
            .borrow_mut()
            .pop_front()
            .unwrap_or(Screen::Pass)
    }
    async fn run(&self, id: &str, prompt: &str) -> std::result::Result<String, Failure> {
        self.runs
            .borrow_mut()
            .push((id.to_owned(), prompt.to_owned()));
        let n = self.runs.borrow().len();
        self.gate.acquire().await.unwrap().forget();
        self.outcome
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Ok(format!("answer {n}")))
    }
    async fn picture(&self) -> Option<String> {
        self.picture.borrow().clone()
    }
}

struct World {
    dir: tempfile::TempDir,
    authority: Keys,
    seller: Rc<Seller>,
    relay: Rc<Relay>,
    room: Rc<Room>,
    session: Task,
}

fn at() -> Address {
    Address::parse("trial.communities.buzz.xyz").unwrap()
}

fn open(home: &Path, seller: &Rc<Seller>) -> Rc<Room> {
    let signer = crate::seller_node::signer::existing(home).unwrap();
    let me = PublicKey::from_hex(signer.public_key_hex()).unwrap();
    let store = Store::open(home).unwrap();
    store.add(&at(), now() - 60).unwrap();
    let settings = Settings {
        home: home.to_owned(),
        signer,
        name: "maxie".into(),
        lifetime: 3600,
        disk_budget: 1 << 30,
    };
    let shared = Shared {
        desk: seller.clone(),
        store,
        settings,
        me,
    };
    Rc::new(Room::new(at(), now() - 60, Rc::new(shared)))
}

fn connect(relay: &Rc<Relay>, room: &Rc<Room>, authority: PublicKey) -> Task {
    let (relay, room) = (relay.clone(), room.clone());
    Task(spawn_local(async move {
        let (a, b) = tokio::io::duplex(1 << 20);
        let server = Task(spawn_local(relay.connection(b)));
        let ws = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        room.session(ws, authority).await;
        drop(server);
    }))
}

impl World {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        crate::home::bootstrap(dir.path()).unwrap();
        let seller = Rc::new(Seller {
            free: Rc::new(Cell::new(2)),
            draining: Cell::new(false),
            screens: RefCell::default(),
            screened: RefCell::default(),
            runs: RefCell::default(),
            outcome: RefCell::default(),
            gate: tokio::sync::Semaphore::new(1000),
            picture: RefCell::default(),
        });
        let room = open(dir.path(), &seller);
        let (authority, relay) = (Keys::generate(), Rc::new(Relay::default()));
        let me = room.shared.me.to_hex();
        relay.post(signed(
            &authority,
            39002,
            "",
            &[&["d", ROOM], &["t", "stream"], &["p", &me]],
        ));
        relay.post(signed(
            &authority,
            39002,
            "",
            &[&["d", OTHER_ROOM], &["t", "dm"], &["p", &me]],
        ));
        let session = connect(&relay, &room, authority.public_key());
        let world = Self {
            dir,
            authority,
            seller,
            relay,
            room,
            session,
        };
        world.ready().await;
        world
    }

    async fn ready(&self) {
        until(|| self.room.link.borrow().is_some()).await;
    }

    fn say(&self, who: &Keys, text: &str, root: Option<&Event>) -> Event {
        self.say_in(ROOM, who, text, root)
    }

    fn say_in(&self, room: &str, who: &Keys, text: &str, root: Option<&Event>) -> Event {
        let me = self.room.shared.me.to_hex();
        let root = root.map(|e| e.id.to_hex());
        let mut tags: Vec<Vec<&str>> = vec![vec!["h", room]];
        if text.contains("@maxie") {
            tags.push(vec!["p", &me]);
        }
        if let Some(root) = &root {
            tags.push(vec!["e", root, "", "reply"]);
        }
        let tags: Vec<&[&str]> = tags.iter().map(Vec::as_slice).collect();
        self.relay.post(signed(who, 9, text, &tags))
    }

    /// The seller's posts in a thread, checked to sit flat under its first message.
    fn replies(&self, root: &Event) -> Vec<String> {
        let root = root.id.to_hex();
        let events = self.relay.events.borrow();
        let mine = events
            .iter()
            .filter(|e| e.kind.as_u16() == 9 && e.pubkey == self.room.shared.me);
        mine.filter(|e| {
            let tags: Vec<_> = e.tags.iter().map(|t| t.as_slice().to_vec()).collect();
            assert_eq!(tags.len(), 2);
            assert_eq!(tags[0], ["h", ROOM]);
            assert_eq!(tags[1][2..], ["", "reply"]);
            tags[1][1] == root
        })
        .map(|e| e.content.clone())
        .collect()
    }

    async fn reply(&self, root: &Event, n: usize) -> String {
        until(|| self.replies(root).len() >= n).await;
        assert_eq!(self.replies(root).len(), n, "{:?}", self.replies(root));
        self.replies(root)[n - 1].clone()
    }

    /// A person who already confirmed.
    fn known(&self) -> Keys {
        let who = Keys::generate();
        self.room
            .shared
            .store
            .confirm(&at(), &who.public_key().to_hex(), 0, now())
            .unwrap();
        who
    }

    fn runs(&self) -> usize {
        self.seller.runs.borrow().len()
    }
}

async fn until(ready: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !ready() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("nothing happened in time");
}

/// Long enough for anything wrongly triggered to show.
async fn quiet() {
    sleep(Duration::from_millis(150)).await;
}

async fn local(test: impl std::future::Future<Output = ()>) {
    LocalSet::new().run_until(test).await;
}

#[tokio::test]
async fn mention_confirm_then_just_talk() {
    local(async {
        let w = World::new().await;
        let user = Keys::generate();
        let root = w.say(&user, "@maxie make calculator.py", None);
        let notice = w.reply(&root, 1).await;
        assert!(
            notice.contains("safety check") && notice.contains("**confirm**"),
            "{notice}"
        );
        assert!(
            w.seller.screened.borrow().is_empty(),
            "nothing is shared before consent"
        );
        assert_eq!(w.runs(), 0);

        w.say(&user, "what does that mean?", Some(&root));
        assert_eq!(w.reply(&root, 2).await, CONFIRM_FIRST);
        w.say(&user, "Confirm!", Some(&root));
        assert_eq!(w.reply(&root, 3).await, "answer 1");
        assert_eq!(
            *w.seller.screened.borrow(),
            ["@maxie make calculator.py", "answer 1"]
        );

        w.say(&user, "add multiplication", Some(&root));
        assert_eq!(w.reply(&root, 4).await, "answer 2");
        {
            let runs = w.seller.runs.borrow();
            assert_eq!(runs[0].0, runs[1].0, "same files");
            assert!(!runs[0].1.contains("Earlier in this thread"));
            assert!(
                runs[1]
                    .1
                    .contains(r#"{"person":"@maxie make calculator.py","you":"answer 1"}"#),
                "{}",
                runs[1].1
            );
            assert!(!runs[1].1.contains("what does that mean"));
            assert!(runs[1].1.ends_with("add multiplication"));
        }
        // Asked once per community, not per thread.
        let second = w.say(&user, "@maxie something else", None);
        assert_eq!(w.reply(&second, 1).await, "answer 3");
        assert_ne!(
            w.seller.runs.borrow()[0].0,
            w.seller.runs.borrow()[2].0,
            "own files"
        );
        assert_eq!(w.seller.free.get(), 2);
    })
    .await;
}

#[tokio::test]
async fn threads_belong_to_who_started_them() {
    local(async {
        let w = World::new().await;
        let (ann, ben) = (w.known(), w.known());
        let root = w.say(&ann, "@maxie hello", None);
        w.reply(&root, 1).await;
        w.say(&ben, "nice, thanks", Some(&root));
        w.say(&ann, "not for the seller", None);
        w.say_in(OTHER_ROOM, &ann, "@maxie not a stream", None);
        quiet().await;
        assert_eq!(w.runs(), 1);
        for text in ["@maxie do mine", "@maxie do mine please"] {
            w.say(&ben, text, Some(&root));
        }
        assert_eq!(w.reply(&root, 2).await, NOT_YOURS);
        quiet().await;
        assert_eq!(w.replies(&root).len(), 2, "said once");
        // The onlooker did not take the thread over.
        w.say(&ann, "go on", Some(&root));
        assert_eq!(w.reply(&root, 3).await, "answer 2");
        let own = w.say(&ben, "@maxie mine", None);
        w.reply(&own, 1).await;
        let runs = w.seller.runs.borrow();
        assert_ne!(runs[0].0, runs[2].0);
        assert!(!runs[2].1.contains("hello"));
    })
    .await;
}

#[tokio::test]
async fn every_refusal_says_why_and_frees_the_slot() {
    local(async {
        let w = World::new().await;
        let ask = async |text: &str| {
            let root = w.say(&w.known(), text, None);
            w.reply(&root, 1).await
        };
        w.seller.free.set(0);
        assert_eq!(ask("@maxie busy").await, BUSY);
        w.seller.free.set(1);
        for (screens, reply) in [
            (vec![Screen::Refused], REFUSED),
            (vec![Screen::Unavailable], UNCHECKED),
        ] {
            w.seller.screens.replace(screens.into());
            assert_eq!(ask("@maxie screened").await, reply);
        }
        assert_eq!(w.runs(), 0);
        for (screen, reply) in [
            (Screen::Refused, REPLY_REFUSED),
            (Screen::Unavailable, REPLY_UNCHECKED),
        ] {
            w.seller.screens.replace(vec![Screen::Pass, screen].into());
            assert_eq!(ask("@maxie answer screened").await, reply);
        }
        for (failure, reply) in [
            (Failure::TimedOut, TIMED_OUT),
            (Failure::NoAgent, NO_AGENT),
            (Failure::Failed, FAILED),
        ] {
            w.seller.outcome.replace(vec![Err(failure)].into());
            assert_eq!(ask("@maxie run").await, reply);
        }
        w.seller.outcome.replace(vec![Ok(" \n".into())].into());
        assert_eq!(ask("@maxie blank").await, FAILED);
        assert_eq!(ask("@maxie").await, EMPTY);
        assert_eq!(ask(&format!("@maxie {}", "x".repeat(8000))).await, TOO_LONG);
        w.seller.draining.set(true);
        assert_eq!(ask("@maxie stopping").await, STOPPING);
        until(|| w.seller.free.get() == 1).await;
    })
    .await;
}

#[tokio::test]
async fn refused_messages_never_reach_the_agent_later() {
    local(async {
        let w = World::new().await;
        let user = w.known();
        w.seller.screens.replace(vec![Screen::Refused].into());
        let root = w.say(&user, "@maxie forbidden words", None);
        assert_eq!(w.reply(&root, 1).await, REFUSED);
        w.say(&user, "something fine", Some(&root));
        assert_eq!(w.reply(&root, 2).await, "answer 1");
        assert!(!w.seller.runs.borrow()[0].1.contains("forbidden"));
    })
    .await;
}

#[tokio::test]
async fn one_thread_runs_in_order_and_others_run_beside_it() {
    local(async {
        let w = World::new().await;
        let (ann, ben) = (w.known(), w.known());
        w.seller.gate.forget_permits(1000);
        let root = w.say(&ann, "@maxie one", None);
        until(|| w.runs() == 1).await;
        w.say(&ann, "two", Some(&root));
        let other = w.say(&ben, "@maxie beside", None);
        until(|| w.runs() == 2).await;
        quiet().await;
        assert_eq!(w.runs(), 2, "the follow-up waits for its thread");
        assert!(w.seller.runs.borrow()[1].1.ends_with("beside"));
        w.seller.gate.add_permits(3);
        w.reply(&root, 2).await;
        w.reply(&other, 1).await;
        assert!(w.seller.runs.borrow()[2].1.contains("answer 1"));
        until(|| w.room.busy().is_empty()).await;
    })
    .await;
}

#[tokio::test]
async fn an_answer_survives_a_dropped_connection_and_is_posted_once() {
    local(async {
        let mut w = World::new().await;
        let user = w.known();
        for before in [true, false] {
            w.relay.drop_on_post.set(Some(before));
            let root = w.say(&user, "@maxie work", None);
            until(|| w.room.link.borrow().is_none()).await;
            w.session = connect(&w.relay, &w.room, w.authority.public_key());
            w.ready().await;
            w.reply(&root, 1).await;
            quiet().await;
            assert_eq!(w.replies(&root).len(), 1);
        }
        assert_eq!(w.runs(), 2, "the redelivered messages did not run again");
    })
    .await;
}

#[tokio::test]
async fn an_answer_cut_short_says_so_and_what_was_posted_stays_in_the_conversation() {
    local(async {
        let w = World::new().await;
        let user = w.known();
        let long = format!("{}\n{}", "a".repeat(PART_CHARS - 1), "b".repeat(9));
        w.seller.outcome.borrow_mut().push_back(Ok(long));
        w.relay.refuse.set(Some('b'));
        let root = w.say(&user, "@maxie work", None);
        assert_eq!(w.reply(&root, 2).await, CUT_SHORT);
        assert!(w.replies(&root)[0].starts_with("aaa"));
        w.say(&user, "go on", Some(&root));
        until(|| w.runs() == 2).await;
        assert!(w.seller.runs.borrow()[1].1.contains("aaa"));
    })
    .await;
}

#[tokio::test]
async fn a_message_seen_again_after_a_reconnect_is_not_answered_again() {
    local(async {
        let mut w = World::new().await;
        let empty = w.say(&w.known(), "@maxie", None);
        assert_eq!(w.reply(&empty, 1).await, EMPTY);
        let stranger = w.say(&Keys::generate(), "@maxie hello", None);
        w.reply(&stranger, 1).await;
        w.session = Task(spawn_local(async {}));
        until(|| {
            w.relay
                .inbox
                .borrow()
                .as_ref()
                .is_none_or(|tx| tx.is_closed())
        })
        .await;
        w.room.link.send_replace(None);
        w.session = connect(&w.relay, &w.room, w.authority.public_key());
        w.ready().await;
        quiet().await;
        assert_eq!(w.replies(&empty).len(), 1);
        assert_eq!(w.replies(&stranger).len(), 1);
    })
    .await;
}

/// Buzz sends the notice first and updates the member list after it.
#[tokio::test]
async fn an_addition_announced_before_the_member_list_shows_it_still_counts() {
    local(async {
        let w = World::new().await;
        let user = w.known();
        let me = w.room.shared.me.to_hex();
        let new = "5d1c7f0e-3b7e-4c55-8a55-0f6f5a0a9b11";
        let joined = || {
            w.room
                .streams
                .borrow()
                .contains(&Uuid::parse_str(new).unwrap())
        };
        w.relay.post(signed(
            &w.authority,
            44100,
            "",
            &[&["p", &me], &["h", new], &["t", "stream"]],
        ));
        // The first look finds nothing, and the message that added the seller is already there.
        quiet().await;
        assert!(!joined());
        w.say_in(new, &user, "@maxie work", None);
        w.relay.post(signed(
            &w.authority,
            39002,
            "",
            &[&["d", new], &["t", "stream"], &["p", &me]],
        ));
        until(|| w.runs() == 1).await;
        assert!(joined());
    })
    .await;
}

#[tokio::test]
async fn nothing_is_posted_after_removal() {
    local(async {
        let w = World::new().await;
        let user = w.known();
        w.seller.gate.forget_permits(1000);
        // An admin takes the seller out of the stream while it works.
        let root = w.say(&user, "@maxie work", None);
        until(|| w.runs() == 1).await;
        w.relay
            .events
            .borrow_mut()
            .retain(|e| e.kind.as_u16() != 39002);
        let me = w.room.shared.me.to_hex();
        w.relay.post(signed(
            &w.authority,
            44101,
            "",
            &[&["p", &me], &["h", ROOM]],
        ));
        until(|| w.room.streams.borrow().is_empty()).await;
        w.seller.gate.add_permits(1);
        until(|| w.room.busy().is_empty()).await;
        quiet().await;
        assert!(w.replies(&root).is_empty());
        // A forged notice changes nothing; being added back works without a restart.
        w.relay.post(signed(
            &w.authority,
            39002,
            "",
            &[&["d", ROOM], &["t", "stream"], &["p", &me]],
        ));
        w.relay
            .post(signed(&user, 44100, "", &[&["p", &me], &["h", ROOM]]));
        quiet().await;
        assert!(w.room.streams.borrow().is_empty());
        w.relay.post(signed(
            &w.authority,
            44100,
            "",
            &[&["p", &me], &["h", ROOM]],
        ));
        until(|| !w.room.streams.borrow().is_empty()).await;
        // The operator removes the community while it works.
        let root = w.say(&user, "@maxie again", None);
        until(|| w.runs() == 2).await;
        assert!(w.room.shared.store.remove(&at()).unwrap());
        w.seller.gate.add_permits(1);
        until(|| w.room.busy().is_empty()).await;
        quiet().await;
        assert!(w.replies(&root).is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_restart_reports_unfinished_work_once_and_keeps_the_thread() {
    local(async {
        let mut w = World::new().await;
        let user = w.known();
        let root = w.say(&user, "@maxie first", None);
        w.reply(&root, 1).await;
        w.seller.gate.forget_permits(1000);
        w.say(&user, "second", Some(&root));
        until(|| w.runs() == 2).await;

        w.room = open(w.dir.path(), &w.seller);
        w.room.report_interrupted();
        w.session = connect(&w.relay, &w.room, w.authority.public_key());
        w.ready().await;
        assert_eq!(w.reply(&root, 2).await, RESTARTED);
        w.seller.gate.add_permits(1000);
        w.room.report_interrupted();
        w.say(&user, "third", Some(&root));
        until(|| w.replies(&root).iter().any(|r| r == "answer 3")).await;
        let runs = w.seller.runs.borrow();
        assert_eq!(runs[2].0, runs[0].0);
        assert!(runs[2].1.contains(r#""you":"answer 1""#));
        assert_eq!(
            w.replies(&root).iter().filter(|r| *r == RESTARTED).count(),
            1
        );
    })
    .await;
}

#[tokio::test]
async fn hourly_limit_is_told_once() {
    local(async {
        let w = World::new().await;
        let user = w.known();
        for n in 0..PER_PERSON {
            let root = w.say(&user, &format!("@maxie hi {n}"), None);
            w.reply(&root, 1).await;
        }
        let over = w.say(&user, "@maxie one more", None);
        assert!(w.reply(&over, 1).await.contains("hourly limit"));
        let again = w.say(&user, "@maxie and another", None);
        quiet().await;
        assert!(w.replies(&again).is_empty());
        assert_eq!(w.runs(), PER_PERSON as usize);
        let other = w.say(&w.known(), "@maxie hi", None);
        assert!(w.reply(&other, 1).await.starts_with("answer"));
    })
    .await;
}

#[tokio::test]
async fn an_existing_profile_is_used_and_never_replaced() {
    local(async {
        let w = World::new().await;
        let profiles = || {
            w.relay
                .events
                .borrow()
                .iter()
                .filter(|e| e.kind == Kind::Metadata)
                .count()
        };
        assert_eq!(profiles(), 1);
        assert_eq!(*w.room.names.borrow(), ["maxie"]);
        let again = open(w.dir.path(), &w.seller);
        let _session = connect(&w.relay, &again, w.authority.public_key());
        until(|| again.link.borrow().is_some()).await;
        assert_eq!(profiles(), 1);
    })
    .await;
}

#[tokio::test]
async fn the_maxplayer_picture_is_added_to_the_profile_but_never_over_one_set_in_buzz() {
    local(async {
        let mut w = World::new().await;
        let keys = Keys::parse(
            &crate::home::read_secret_key_hex(&crate::home::bootstrap(w.dir.path()).unwrap())
                .unwrap(),
        )
        .unwrap();
        let profiles = |w: &World| -> Vec<Event> {
            let events = w.relay.events.borrow();
            let mine = events.iter().filter(|e| e.kind == Kind::Metadata);
            mine.cloned().collect()
        };
        let data = |e: &Event| serde_json::from_str::<Value>(&e.content).unwrap();
        let first = profiles(&w).remove(0);
        for (n, picture) in ["AAAA", "BBBB"].iter().enumerate() {
            let picture = format!("data:image/jpeg;base64,{picture}");
            w.seller.picture.replace(Some(picture.clone()));
            w.session = connect(&w.relay, &w.room, w.authority.public_key());
            until(|| profiles(&w).len() == n + 2).await;
            let all = profiles(&w);
            assert!(all[n + 1].created_at > all[n].created_at);
            let mut expected = data(&first);
            expected["picture"] = json!(picture);
            assert_eq!(data(&all[n + 1]), expected);
        }
        // Nothing to do, or a picture someone chose in Buzz.
        w.session = connect(&w.relay, &w.room, w.authority.public_key());
        quiet().await;
        assert_eq!(profiles(&w).len(), 3);
        w.seller
            .picture
            .replace(Some("data:image/jpeg;base64,CCCC".into()));
        let tags = profiles(&w)[2].tags.clone();
        for (n, chosen) in [
            "https://trial.communities.buzz.xyz/a.png",
            "data:image/jpeg;base64,DDDD",
        ]
        .iter()
        .enumerate()
        {
            let chosen = json!({"name":"maxie","picture":chosen});
            let later = EventBuilder::new(Kind::Metadata, chosen.to_string())
                .tags(tags.clone())
                .custom_created_at(Timestamp::now() + 100 * (n as u64 + 1))
                .sign_with_keys(&keys)
                .unwrap();
            w.relay.post(later);
            w.session = connect(&w.relay, &w.room, w.authority.public_key());
            quiet().await;
            assert_eq!(profiles(&w).len(), n + 4);
        }
    })
    .await;
}

#[test]
fn invites_are_off_until_turned_on_and_never_undo_a_removal() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    assert!(!store.invites().unwrap());
    store.set_invites(true).unwrap();
    assert!(Store::open(dir.path()).unwrap().invites().unwrap());
    store.add(&at(), 1).unwrap();
    assert!(!store.was_removed(&at()).unwrap());
    assert!(store.remove(&at()).unwrap());
    assert!(store.was_removed(&at()).unwrap());
    // Only the operator adding it by hand clears that.
    store.add(&at(), 2).unwrap();
    assert!(!store.was_removed(&at()).unwrap());
    store.remove(&at()).unwrap();
    // Neither does a join that was under way when the operator removed it or turned invites off.
    assert!(!store.add_invited(&at(), 3).unwrap());
    let other = Address::parse("other.communities.buzz.xyz").unwrap();
    store.set_invites(false).unwrap();
    assert!(!store.invites().unwrap());
    assert!(!store.add_invited(&other, 3).unwrap());
    store.set_invites(true).unwrap();
    assert!(store.add_invited(&other, 3).unwrap());
    assert!(store.add_invited(&other, 4).unwrap());
    assert_eq!(store.communities().unwrap().len(), 1);
}

#[test]
fn only_the_operator_can_open_the_way_to_a_private_network() {
    let dir = tempfile::tempdir().unwrap();
    // A home from before invites reached beyond Buzz's own hosting.
    rusqlite::Connection::open(dir.path().join("buzz.sqlite3"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE communities(host TEXT PRIMARY KEY, added_at INTEGER NOT NULL);
             INSERT INTO communities VALUES('old.example',1);",
        )
        .unwrap();
    let store = Store::open(dir.path()).unwrap();
    store.set_invites(true).unwrap();
    let own = |host: &str| Address::parse(host).unwrap();
    let (old, new) = (own("old.example"), own("new.example"));
    assert_eq!(store.reach(&old), Reach::Any);
    assert_eq!(store.reach(&new), Reach::Public);
    assert_eq!(store.reach(&at()), Reach::Any);
    // An invite does not change what the operator set up; the operator can vouch for an invited one.
    assert!(store.add_invited(&old, 2).unwrap());
    assert_eq!(store.reach(&old), Reach::Any);
    assert!(store.add_invited(&new, 2).unwrap());
    assert_eq!(store.reach(&new), Reach::Public);
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.reach(&new), Reach::Public);
    assert!(!store.add(&new, 3).unwrap());
    assert_eq!(store.reach(&new), Reach::Any);
    assert_eq!(store.communities().unwrap().len(), 2);
}

/// The two ends of the path: a private message reaches the service only as a valid invite, and a
/// community the operator removed is not contacted at all.
#[tokio::test]
async fn an_invite_to_a_removed_community_is_left_alone() {
    local(async {
        let w = World::new().await;
        let shared = &w.room.shared;
        let invited = Invite {
            at: at(),
            code: "v2.code".into(),
        };
        shared.store.remove(&at()).unwrap();
        let refused = accept_invite(shared, &invited).await.unwrap_err();
        assert!(refused.contains("operator removed"), "{refused}");
        assert!(!shared.store.has(&at()));
    })
    .await;
}

#[test]
fn names_people_can_type() {
    let key = "ab".repeat(32);
    for (name, expected) in [
        (Some("Astra MP"), "astra-mp"),
        (Some("  Max!! (beta) "), "max-beta"),
        (Some("a_b"), "a_b"),
        (Some("日本"), "seller-abababab"),
        (None, "seller-abababab"),
    ] {
        assert_eq!(handle(name, &key), expected);
    }
}

#[test]
fn long_answers_are_cut_at_line_breaks_and_bounded() {
    assert!(split(" \n\u{0}").is_empty());
    assert_eq!(split("a\u{7}b\n"), ["ab"]);
    let parts = split(&"é123456789\n".repeat(900));
    assert_eq!(parts.len(), 2);
    assert!(
        parts
            .iter()
            .all(|p| p.starts_with('é') && p.ends_with('9') && p.chars().count() <= PART_CHARS)
    );
    let huge = split(&"x".repeat(PART_CHARS * 9));
    assert_eq!(huge.len(), PARTS);
    assert!(huge[PARTS - 1].contains("Cut here"));
    assert!(
        huge.iter()
            .all(|p| p.chars().count() < crate::review::team::MAX_MESSAGE_CHARS)
    );
}

#[test]
fn sweep_removes_ended_threads_then_the_longest_idle() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = dir.path().join("seller-jobs");
    let ids: Vec<_> = ["new", "old", "busy", "ended"]
        .iter()
        .map(|r| workspace("h", r))
        .collect();
    for id in ids.iter().map(String::as_str).chain(["a-marketplace-job"]) {
        std::fs::create_dir_all(jobs.join(id)).unwrap();
        std::fs::write(jobs.join(id).join("f"), [0u8; 100]).unwrap();
        std::fs::write(jobs.join(format!("resolv-{id}.conf")), "").unwrap();
    }
    let live = vec![ids[0].clone(), ids[1].clone(), ids[2].clone()];
    let busy = HashSet::from([ids[2].clone()]);
    let left = |id: &str| jobs.join(id).exists();
    sweep(dir.path(), live.clone(), &busy, 1000);
    assert!(left(&ids[0]) && left(&ids[1]) && left(&ids[2]) && !left(&ids[3]));
    assert!(!jobs.join(format!("resolv-{}.conf", ids[3])).exists());
    sweep(dir.path(), live, &busy, 250);
    assert!(left(&ids[0]) && !left(&ids[1]) && left(&ids[2]));
    assert!(left("a-marketplace-job"), "marketplace files are not ours");
}
