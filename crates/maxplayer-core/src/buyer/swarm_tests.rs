//! The swarm engine against a stub seller and stub relay (docs/specs/swarm.md §12, PR 4).
use super::*;
use crate::gateway::nostr::event_builder;
use crate::heartbeat::HeartbeatDraft;
use nostr_sdk::prelude::{JsonUtil, Keys, Timestamp};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const DAY: u64 = 86_400;
/// 01:00 UTC: every test runs inside one UTC day.
const T0: u64 = 1_800_000_000 - (1_800_000_000 % DAY) + 3_600;
const MINT: &str = "https://mint.example";

fn sign(keys: &Keys, draft: &EventDraft, at: u64) -> Event {
    event_builder(draft)
        .unwrap()
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(keys)
        .unwrap()
}

/// A relay plus sellers: swarm events as published, a fresh heartbeat per seller on every read,
/// and a seller that is awarded every post at once and delivers when the test says so.
#[derive(Default)]
struct Stub {
    now: AtomicU64,
    events: StdMutex<Vec<Event>>,
    sellers: StdMutex<Vec<(Keys, u64)>>,
    /// Every post attempt, failed ones included.
    posts: StdMutex<Vec<Value>>,
    jobs: StdMutex<BTreeMap<String, TaskView>>,
    turns: StdMutex<BTreeMap<String, TaskView>>,
    /// `(session job id, follow-up id, turn)`.
    replies: StdMutex<Vec<(String, String, u32)>>,
    /// The `deadline_secs` each reply asked for, in order.
    reply_secs: StdMutex<Vec<u64>>,
    closes: StdMutex<Vec<String>>,
    published: StdMutex<Vec<EventDraft>>,
    session_claims: AtomicBool,
    refuse_reply: AtomicBool,
    fail_post: AtomicBool,
    /// The error a failing post returns (empty: `relay down`).
    post_error: StdMutex<String>,
    next: AtomicU64,
    /// `(slots, free_slots)` every seller's beat states; `None` states none (an older seller).
    seats: StdMutex<Option<(usize, usize)>>,
    /// The `created_at` of every seller's beat; `None`: the stub's `now` (a seller clock in step).
    beat_at: StdMutex<Option<u64>>,
}

impl Stub {
    fn id(&self) -> String {
        format!("{:064x}", self.next.fetch_add(1, Ordering::SeqCst) + 1)
    }
    /// `job_id` ended with nothing to pay, as `DaemonIo::task` words it from the stored failure.
    fn fail_job_saying(&self, job_id: &str, reason: &str) {
        self.jobs.lock().unwrap().get_mut(job_id).unwrap().progress = Progress::Failed {
            reason: reason.into(),
            released: true,
            session_open: false,
        };
    }
    fn deliver(&self, job_id: &str) {
        self.jobs.lock().unwrap().get_mut(job_id).unwrap().progress = Progress::Settled {
            answer: Some(format!("answer {job_id}")),
            context_reset: false,
        };
    }
    fn deliver_turn(&self, followup: &str) {
        self.turns
            .lock()
            .unwrap()
            .get_mut(followup)
            .unwrap()
            .progress = Progress::Settled {
            answer: Some(format!("turn answer {followup}")),
            context_reset: false,
        };
    }
    /// The seller refuses `followup` (no delivery, released). `session_open`: its session stays
    /// parked, as a seller does for every refusal but `session_expired`.
    fn refuse_turn(&self, followup: &str, session_open: bool) {
        self.refuse_turn_saying(
            followup,
            session_open,
            "turn 2: refused — delivery_failed: answer over the inline cap",
        );
    }
    /// [`Self::refuse_turn`] with the outcome text the buyer has for it so far.
    fn refuse_turn_saying(&self, followup: &str, session_open: bool, reason: &str) {
        self.turns
            .lock()
            .unwrap()
            .get_mut(followup)
            .unwrap()
            .progress = Progress::Failed {
            reason: reason.into(),
            released: true,
            session_open,
        };
    }
    fn posts(&self) -> Vec<Value> {
        self.posts.lock().unwrap().clone()
    }
    fn job_ids(&self) -> Vec<String> {
        self.jobs.lock().unwrap().keys().cloned().collect()
    }
}

#[async_trait::async_trait]
impl SwarmIo for Stub {
    fn now(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
    async fn read(&self, _since: u64) -> Result<Vec<Event>, String> {
        let mut out = self.events.lock().unwrap().clone();
        for (keys, rate) in self.sellers.lock().unwrap().iter() {
            let mut beat = HeartbeatDraft::new(true, 0, *rate, vec![MINT.into()]);
            if let Some((total, free)) = *self.seats.lock().unwrap() {
                beat = beat.with_slots(crate::heartbeat::SeatSlots::new(total, free));
            }
            let beat = beat.to_event_draft();
            let at = (*self.beat_at.lock().unwrap()).unwrap_or(self.now());
            out.push(sign(keys, &beat, at));
        }
        Ok(out)
    }
    async fn publish(&self, draft: EventDraft, _created_at: u64) -> Result<String, String> {
        self.published.lock().unwrap().push(draft);
        Ok(self.id())
    }
    async fn post(&self, params: Value) -> Result<Option<String>, String> {
        self.posts.lock().unwrap().push(params);
        if self.fail_post.load(Ordering::SeqCst) {
            let error = self.post_error.lock().unwrap().clone();
            return Err(if error.is_empty() {
                "relay down".into()
            } else {
                error
            });
        }
        let id = self.id();
        self.jobs.lock().unwrap().insert(
            id.clone(),
            TaskView {
                awarded_at: Some(self.now()),
                session: self.session_claims.load(Ordering::SeqCst),
                progress: Progress::Pending,
            },
        );
        Ok(Some(id))
    }
    async fn task(&self, job_id: &str) -> Result<TaskView, String> {
        self.jobs
            .lock()
            .unwrap()
            .get(job_id)
            .cloned()
            .ok_or_else(|| "unknown job".into())
    }
    async fn reply(
        &self,
        job_id: &str,
        _text: &str,
        secs: u64,
        _cap: u64,
    ) -> Result<(String, u32), String> {
        self.reply_secs.lock().unwrap().push(secs);
        if self.refuse_reply.load(Ordering::SeqCst) {
            return Err("seller does not support sessions; post a new job".into());
        }
        // A refused turn does not count: the buyer sends that turn number again.
        let turn = 2 + {
            let turns = self.turns.lock().unwrap();
            self.replies
                .lock()
                .unwrap()
                .iter()
                .filter(|r| {
                    r.0 == job_id
                        && !matches!(
                            turns.get(&r.1).map(|t| &t.progress),
                            Some(Progress::Failed { .. })
                        )
                })
                .count() as u32
        };
        let fid = self.id();
        self.turns.lock().unwrap().insert(
            fid.clone(),
            TaskView {
                awarded_at: None,
                session: true,
                progress: Progress::Pending,
            },
        );
        self.replies
            .lock()
            .unwrap()
            .push((job_id.to_owned(), fid.clone(), turn));
        Ok((fid, turn))
    }
    async fn turn(&self, _job_id: &str, followup: &str) -> Result<TaskView, String> {
        self.turns
            .lock()
            .unwrap()
            .get(followup)
            .cloned()
            .ok_or_else(|| "unknown turn".into())
    }
    async fn close_session(&self, job_id: &str, _seller: &str) -> Result<(), String> {
        self.closes.lock().unwrap().push(job_id.to_owned());
        Ok(())
    }
}

struct Fx {
    dir: tempfile::TempDir,
    buyer: Keys,
    sellers: Vec<Keys>,
    stub: Stub,
}

impl Fx {
    fn new(sellers: usize, rate: u64) -> Self {
        let fx = Self {
            dir: tempfile::tempdir().unwrap(),
            buyer: Keys::generate(),
            sellers: (0..sellers).map(|_| Keys::generate()).collect(),
            stub: Stub::default(),
        };
        *fx.stub.sellers.lock().unwrap() = fx.sellers.iter().map(|k| (k.clone(), rate)).collect();
        fx.stub.now.store(T0, Ordering::SeqCst);
        fx
    }
    fn me(&self) -> String {
        self.buyer.public_key().to_hex()
    }
    fn seller(&self, i: usize) -> String {
        self.sellers[i].public_key().to_hex()
    }
    fn engine(&self, sessions: bool) -> Engine {
        Engine {
            store: BuyerStore::open(self.dir.path().join("buyer.sqlite")).unwrap(),
            buyer: self.me(),
            sessions,
        }
    }
    fn push(&self, e: Event) {
        self.stub.events.lock().unwrap().push(e);
    }
    fn swarm(&self, d: &str, tasks: &str) {
        let s = Swarm {
            buyer: self.me(),
            id: d.into(),
            name: d.into(),
            purpose: "p".into(),
            status: "open".into(),
            tasks: tasks.into(),
        };
        self.push(sign(&self.buyer, &s.to_event_draft().unwrap(), T0 - 1_000));
    }
    /// Seller `i` joins `swarm` before any job starts; the buyer accepts it buyer-wide.
    fn member(&self, i: usize, swarm: &str) {
        let m = Membership {
            buyer: self.me(),
            swarm: swarm.into(),
            seller: self.seller(i),
            since: T0 - 500,
            minutes: 120,
            status: "joined".into(),
            note: String::new(),
        };
        self.push(sign(
            &self.sellers[i],
            &m.to_event_draft().unwrap(),
            T0 - 500,
        ));
        let d = Decision {
            buyer: self.me(),
            seller: self.seller(i),
            swarm: None,
            decision: "accepted".into(),
            membership_event_id: None,
            reason: String::new(),
        };
        self.push(sign(&self.buyer, &d.to_event_draft().unwrap(), T0 - 400));
    }
    fn job(&self, d: &str, swarm: &str, budget: u64) {
        let j = SwarmJob {
            buyer: self.me(),
            swarm: swarm.into(),
            id: d.into(),
            title: d.into(),
            goal: "goal".into(),
            starts: T0,
            ends: T0 + 6 * 3_600,
            budget_sats: budget,
            status: "scheduled".into(),
            update: None,
            result: None,
        };
        self.push(sign(&self.buyer, &j.to_event_draft().unwrap(), T0 - 100));
    }
    fn at(&self, t: u64) {
        self.stub.now.store(t, Ordering::SeqCst);
    }
    fn queue(&self, e: &Engine, job: &str, text: &str, fresh: bool) -> i64 {
        let t = NewTask {
            text: text.into(),
            duration_secs: MIN_SESSION_TURN_SECS,
            max_sats: 100,
            fresh,
            ..NewTask::default()
        };
        e.store
            .queue_swarm_task(job, &t, "agent", T0 as i64)
            .unwrap()
    }
    /// One swarm `math` with job `math-1`, sellers `0..n` members.
    fn math(sellers: usize, rate: u64, budget: u64, tasks: &str) -> Self {
        let fx = Self::new(sellers, rate);
        fx.swarm("math", tasks);
        for i in 0..sellers {
            fx.member(i, "math");
        }
        fx.job("math-1", "math", budget);
        fx
    }
}

fn task(e: &Engine, id: i64) -> TaskRow {
    e.store.swarm_task(id).unwrap().unwrap()
}

/// §12: fan-out of N tasks over M members, one task per member at a time, all collected.
#[tokio::test]
async fn fan_out_of_n_tasks_over_m_members() {
    let fx = Fx::math(3, 10, 10_000, "public");
    let e = fx.engine(false);
    let ids: Vec<i64> = (0..7)
        .map(|n| fx.queue(&e, "math-1", &format!("task {n}"), false))
        .collect();
    let mut now = T0;
    for _ in 0..6 {
        fx.at(now);
        e.tick(&fx.stub).await.unwrap();
        let running: Vec<String> = e
            .store
            .swarm_tasks("math-1")
            .unwrap()
            .into_iter()
            .filter(|t| t.state == "posted")
            .filter_map(|t| t.seller)
            .collect();
        let distinct: BTreeSet<&String> = running.iter().collect();
        assert_eq!(
            distinct.len(),
            running.len(),
            "one running task per member: {running:?}"
        );
        assert!(running.len() <= 3);
        for j in fx.stub.job_ids() {
            fx.stub.deliver(&j);
        }
        now += 120;
    }
    let posts = fx.stub.posts();
    assert_eq!(posts.len(), 7, "each task posted exactly once");
    let prefix = crate::swarm_minutes::task_prefix(&fx.me(), "math-1");
    let sellers: BTreeSet<String> = (0..3).map(|i| fx.seller(i)).collect();
    let mut requests = BTreeSet::new();
    for p in &posts {
        assert!(p["task"].as_str().unwrap().starts_with(&prefix), "{p}");
        assert_eq!(p["visibility"], "public");
        assert_eq!(p["output"], "text/plain");
        assert_eq!(
            (p["amount_sats"].as_u64(), p["max_sats"].as_u64()),
            (Some(10), Some(10))
        );
        assert!(sellers.contains(p["seller_pubkey"].as_str().unwrap()));
        assert!(requests.insert(p["request_id"].as_str().unwrap().to_owned()));
    }
    for id in ids {
        let t = task(&e, id);
        assert_eq!(t.state, "collected", "{t:?}");
        assert!(t.answer.unwrap().starts_with("answer "));
    }
    // The swarm job went in_progress on the relay, with a tally in `update`.
    let published = fx.stub.published.lock().unwrap().clone();
    let first = published.first().expect("status published");
    assert!(first.tags.iter().any(|t| t.0 == ["status", "in_progress"]));
    assert!(first.tags.iter().any(|t| t.first() == Some("update")));
}

/// §12: the swarm job's budget is never exceeded, counting held and spent prices.
#[tokio::test]
async fn budget_never_exceeded() {
    let fx = Fx::math(3, 100, 250, "public");
    let e = fx.engine(false);
    for n in 0..5 {
        fx.queue(&e, "math-1", &format!("task {n}"), false);
    }
    for round in 0..4 {
        fx.at(T0 + round * 120);
        e.tick(&fx.stub).await.unwrap();
        let committed: u64 = fx
            .stub
            .posts()
            .iter()
            .map(|p| p["amount_sats"].as_u64().unwrap())
            .sum();
        assert!(
            committed <= 250,
            "round {round}: {committed} sats committed of 250"
        );
        for j in fx.stub.job_ids() {
            fx.stub.deliver(&j);
        }
    }
    assert_eq!(fx.stub.posts().len(), 2);
    let job = e.store.swarm_job("math-1").unwrap().unwrap();
    assert!(job.idle_reason.unwrap().contains("would exceed the budget"));
}

/// §12: a restart resumes from the store: a task claimed but not posted is re-posted with the
/// identical request, running tasks keep their sellers busy and settle after the restart.
#[tokio::test]
async fn restart_resumes_from_the_store() {
    let fx = Fx::math(2, 10, 10_000, "public");
    let e = fx.engine(false);
    for n in 0..3 {
        fx.queue(&e, "math-1", &format!("task {n}"), false);
    }
    fx.stub.fail_post.store(true, Ordering::SeqCst);
    assert!(e.tick(&fx.stub).await.is_err());
    let failed = fx.stub.posts();
    assert_eq!(failed.len(), 2);
    drop(e);
    fx.stub.fail_post.store(false, Ordering::SeqCst);
    fx.at(T0 + 30);
    let e = fx.engine(false);
    e.tick(&fx.stub).await.unwrap();
    let posts = fx.stub.posts();
    assert_eq!(
        posts.len(),
        4,
        "the two claimed tasks are re-posted, the third waits: {posts:?}"
    );
    assert_eq!(
        posts[2..].to_vec(),
        failed,
        "identical requests (same request_id)"
    );
    drop(e);
    for j in fx.stub.job_ids() {
        fx.stub.deliver(&j);
    }
    fx.at(T0 + 90);
    let e = fx.engine(false);
    e.tick(&fx.stub).await.unwrap();
    let states: Vec<String> = e
        .store
        .swarm_tasks("math-1")
        .unwrap()
        .into_iter()
        .map(|t| t.state)
        .collect();
    assert_eq!(
        states.iter().filter(|s| *s == "collected").count(),
        2,
        "{states:?}"
    );
    assert_eq!(
        fx.stub.posts().len(),
        5,
        "the freed seller took the third task"
    );
}

/// §12: an expired task frees its seller (deadline + grace, no delivery).
#[tokio::test]
async fn expired_task_frees_its_seller() {
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(false);
    let a = fx.queue(&e, "math-1", "a", false);
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        (task(&e, a).state.as_str(), task(&e, b).state.as_str()),
        ("posted", "queued")
    );
    fx.at(T0 + MIN_SESSION_TURN_SECS + EXPIRED_GRACE_SECS);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, a).state, "posted", "not before deadline + grace");
    fx.at(T0 + MIN_SESSION_TURN_SECS + EXPIRED_GRACE_SECS + 1);
    e.tick(&fx.stub).await.unwrap();
    let ta = task(&e, a);
    assert_eq!(ta.state, "failed");
    assert!(ta.outcome.unwrap().starts_with("expired"));
    assert!(
        !ta.released,
        "an awarded task's funds stay held until settled or released"
    );
    assert_eq!(task(&e, b).state, "posted");
    assert_eq!(task(&e, b).seller, Some(fx.seller(0)));
}

/// An expired task stops holding its seller as soon as the seller's own beat, sent after the
/// deadline, shows its seat free; a beat showing the seat taken keeps the full grace.
#[tokio::test]
async fn an_idle_beat_after_the_deadline_frees_the_seller_before_the_grace() {
    let fx = Fx::math(1, 10, 10_000, "public");
    *fx.stub.seats.lock().unwrap() = Some((1, 1));
    let e = fx.engine(false);
    let a = fx.queue(&e, "math-1", "a", false);
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        (task(&e, a).state.as_str(), task(&e, b).state.as_str()),
        ("posted", "queued")
    );
    let deadline = task(&e, a).deadline_unix.unwrap();
    // Before the deadline an idle-looking beat proves nothing: one task per swarm per seller.
    fx.at(deadline - 1);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, b).state, "queued", "not before the deadline");
    // After it, a beat that shows the seat taken: the seller may still run `a`.
    *fx.stub.seats.lock().unwrap() = Some((1, 0));
    fx.at(deadline + 60);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, b).state, "queued", "a busy seat keeps the grace");
    // The seat is free in a beat sent after the deadline: `b` goes out, `a` stays collectable.
    *fx.stub.seats.lock().unwrap() = Some((1, 1));
    fx.at(deadline + 120);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, b).state, "posted", "freed by the idle beat");
    assert_eq!(task(&e, b).seller, Some(fx.seller(0)));
    assert_eq!(task(&e, a).state, "posted", "a late delivery is still collected");
    assert_eq!(fx.stub.posts().len(), 2);
}

/// The idle beat must come after the buyer's deadline on both clocks and not from more than
/// [`BEAT_SKEW_SECS`] in the future; the upper bound is inclusive.
#[tokio::test]
async fn an_idle_beat_at_the_deadline_or_from_the_future_does_not_free_the_seller() {
    let fx = Fx::math(1, 10, 10_000, "public");
    *fx.stub.seats.lock().unwrap() = Some((1, 1));
    let e = fx.engine(false);
    let a = fx.queue(&e, "math-1", "a", false);
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let deadline = task(&e, a).deadline_unix.unwrap();
    let queued = |why: &str| assert_eq!(task(&e, b).state, "queued", "{why}");
    let beat = |at: u64| *fx.stub.beat_at.lock().unwrap() = Some(at);
    // The seller's clock is past the deadline, the buyer's is not yet.
    fx.at(deadline);
    beat(deadline + 1);
    e.tick(&fx.stub).await.unwrap();
    queued("buyer's clock at the deadline");
    let now = deadline + 300;
    fx.at(now);
    for (at, why) in [
        (deadline, "beat at the deadline"),
        (now + BEAT_SKEW_SECS + 1, "beat from the future"),
    ] {
        beat(at);
        e.tick(&fx.stub).await.unwrap();
        queued(why);
    }
    beat(now + BEAT_SKEW_SECS);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, b).state, "posted", "a beat at the skew bound is trusted");
    // `a` delivers late, after `b` went out: collected once, `b` untouched.
    let job_a = task(&e, a).job_id.unwrap();
    fx.stub.deliver(&job_a);
    fx.at(now + 100);
    *fx.stub.beat_at.lock().unwrap() = None;
    e.tick(&fx.stub).await.unwrap();
    e.tick(&fx.stub).await.unwrap();
    let ta = task(&e, a);
    assert_eq!(ta.state, "collected");
    assert_eq!(ta.answer.as_deref(), Some(format!("answer {job_a}").as_str()));
    assert!(holds_budget(&ta), "a collected late task still counts against the budget");
    assert_eq!(task(&e, b).state, "posted");
    assert_eq!(fx.stub.posts().len(), 2, "no third post");
}

/// The seller's seat-freed beat comes 5-20 s after the deadline (drain tick + debounce) and the
/// next one only a heartbeat interval (300 s) later: that first beat must count.
#[tokio::test]
async fn the_debounced_seat_freed_beat_just_after_the_deadline_frees_the_seller() {
    let fx = Fx::math(1, 10, 10_000, "public");
    *fx.stub.seats.lock().unwrap() = Some((1, 1));
    let e = fx.engine(false);
    let a = fx.queue(&e, "math-1", "a", false);
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let deadline = task(&e, a).deadline_unix.unwrap();
    *fx.stub.beat_at.lock().unwrap() = Some(deadline + 15);
    fx.at(deadline + 20);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, b).state, "posted");
}

/// An expired session turn keeps its seller for the whole grace even with an idle beat: the next
/// task would ride the same session and sweep this turn as no_response, losing its late delivery.
#[tokio::test]
async fn an_expired_session_turn_keeps_its_seller_and_its_late_delivery_is_collected() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let (_a, job_a) = session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let tb = task(&e, b);
    assert_eq!((tb.state.as_str(), tb.turn), ("posted", Some(2)));
    let c = fx.queue(&e, "math-1", "c", false);
    *fx.stub.seats.lock().unwrap() = Some((1, 1));
    let deadline = tb.deadline_unix.unwrap();
    fx.at(deadline + 120);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, c).state, "queued", "an expired turn is not freed early");
    assert_eq!(fx.stub.replies.lock().unwrap().len(), 1, "no turn 3 yet");
    assert_eq!(task(&e, b).state, "posted");
    // The turn delivers late: collected, the session stays open and `c` rides it as turn 3.
    fx.stub.deliver_turn(tb.followup_id.as_deref().unwrap());
    fx.at(deadline + 180);
    e.tick(&fx.stub).await.unwrap();
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, b).state, "collected");
    let tc = task(&e, c);
    assert_eq!(
        (tc.state.as_str(), tc.turn, tc.session_job_id.as_deref()),
        ("posted", Some(3), Some(job_a.as_str()))
    );
    let s = e.store.swarm_session("math-1", &fx.seller(0)).unwrap().unwrap();
    assert_ne!(s.state, "dead");
}

/// A failed turn marks only the session it rode dead, and not while a later turn of it runs.
#[tokio::test]
async fn a_failed_turn_does_not_kill_another_or_a_newer_session() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let (_a, job_a) = session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let tb = task(&e, b);
    assert_eq!(tb.turn, Some(2));
    let state = || {
        e.store
            .swarm_session("math-1", &fx.seller(0))
            .unwrap()
            .unwrap()
            .state
    };
    // A turn of another session job.
    let other = TaskRow {
        id: tb.id + 1000,
        session_job_id: Some("ab".repeat(32)),
        ..tb.clone()
    };
    e.session_dead(&other, T0 + 200).unwrap();
    assert_eq!(state(), "open", "another session's turn");
    // An earlier turn of this session failing while turn 2 runs. `last_turn` is set back to 0 so
    // only the later-turn guard (not the settled-turn one) stands between it and the kill.
    let set_last = |n: u32| {
        e.store
            .put_swarm_session("math-1", &fx.seller(0), &job_a, n, "open", T0 + 200)
            .unwrap()
    };
    set_last(0);
    let earlier = TaskRow {
        id: tb.id + 1001,
        turn: Some(1),
        ..tb.clone()
    };
    e.session_dead(&earlier, T0 + 200).unwrap();
    assert_eq!(state(), "open", "a later turn is running");
    set_last(1);
    // #1475 review r1 L7: a retry of turn 2 (another task, same turn number) is running.
    let retried = TaskRow {
        id: tb.id + 1002,
        ..tb.clone()
    };
    e.session_dead(&retried, T0 + 200).unwrap();
    assert_eq!(state(), "open", "a retry of the same turn is running");
    // Turn 2 itself failing does kill it.
    e.session_dead(&tb, T0 + 200).unwrap();
    assert_eq!(state(), "dead");
    assert_eq!(tb.session_job_id.as_deref(), Some(job_a.as_str()));
    // A turn the session already got past (turn 2 settled, last_turn 2) failing late does not.
    e.store
        .put_swarm_session("math-1", &fx.seller(0), &job_a, 2, "open", T0 + 300)
        .unwrap();
    e.session_dead(&tb, T0 + 300).unwrap();
    assert_eq!(state(), "open", "a settled turn failing late");
}

/// A seller with several seats is freed only when all of them are free: one free seat of two may
/// sit next to the one still running the expired task.
#[tokio::test]
async fn one_free_seat_of_several_does_not_free_an_expired_task() {
    let fx = Fx::math(1, 10, 10_000, "public");
    *fx.stub.seats.lock().unwrap() = Some((2, 2));
    let e = fx.engine(false);
    let a = fx.queue(&e, "math-1", "a", false);
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let deadline = task(&e, a).deadline_unix.unwrap();
    *fx.stub.seats.lock().unwrap() = Some((2, 1));
    fx.at(deadline + 60);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, b).state, "queued", "one of two seats free");
    *fx.stub.seats.lock().unwrap() = Some((2, 2));
    fx.at(deadline + 120);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, b).state, "posted", "both seats free");
}

/// §1.14 (Josip 18 Nov): a member of two of this buyer's swarms runs one task at a time across
/// both, never one from each at once; the next goes out once the running one is collected.
#[tokio::test]
async fn member_of_two_swarms_runs_one_task_across_both() {
    let fx = Fx::new(1, 10);
    fx.swarm("math", "public");
    fx.swarm("physics", "public");
    fx.member(0, "math");
    fx.member(0, "physics");
    fx.job("math-1", "math", 10_000);
    fx.job("phys-1", "physics", 10_000);
    let e = fx.engine(false);
    let m1 = fx.queue(&e, "math-1", "m1", false);
    let m2 = fx.queue(&e, "math-1", "m2", false);
    let p1 = fx.queue(&e, "phys-1", "p1", false);
    e.tick(&fx.stub).await.unwrap();
    let states = [m1, m2, p1].map(|id| task(&e, id).state);
    assert_eq!(states, ["posted", "queued", "queued"].map(String::from));
    assert_eq!(fx.stub.posts().len(), 1, "one task across both swarms");
    for job in ["math-1", "phys-1"] {
        let why = e
            .store
            .swarm_job(job)
            .unwrap()
            .unwrap()
            .idle_reason
            .unwrap();
        assert!(why.contains("1 busy"), "{job}: {why}");
    }
    // Later ticks while m1 still runs: nothing more, from either swarm or a new job.
    fx.job("math-2", "math", 10_000);
    fx.at(T0 + 60);
    e.tick(&fx.stub).await.unwrap();
    let m3 = fx.queue(&e, "math-2", "m3", false);
    fx.at(T0 + 120);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        task(&e, p1).state,
        "queued",
        "busy in math, so not sent physics"
    );
    assert_eq!(task(&e, m3).state, "queued", "busy across a swarm's jobs");
    assert_eq!(fx.stub.posts().len(), 1);
    // m1 collected: the seller is free again and gets exactly one next task.
    let job_m1 = fx.stub.job_ids()[0].clone();
    fx.stub.deliver(&job_m1);
    fx.at(T0 + 300);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, m1).state, "collected");
    let running = [m2, m3, p1]
        .iter()
        .filter(|&&id| task(&e, id).state == "posted")
        .count();
    assert_eq!(running, 1, "one next task, not one per swarm");
    assert_eq!(fx.stub.posts().len(), 2);
}

/// §1.14 with free seats: a seller whose fresh beat states two free seats gets one task from
/// each of two swarms at once — still one per swarm — and the third swarm's waits until a newer
/// beat shows a seat.
#[tokio::test]
async fn a_seller_with_free_seats_runs_a_task_from_each_swarm() {
    let fx = Fx::new(1, 10);
    *fx.stub.seats.lock().unwrap() = Some((2, 2));
    for (swarm, job) in [("math", "math-1"), ("physics", "phys-1"), ("bio", "bio-1")] {
        fx.swarm(swarm, "public");
        fx.member(0, swarm);
        fx.job(job, swarm, 10_000);
    }
    let e = fx.engine(false);
    let m1 = fx.queue(&e, "math-1", "m1", false);
    let m2 = fx.queue(&e, "math-1", "m2", false);
    let p1 = fx.queue(&e, "phys-1", "p1", false);
    let b1 = fx.queue(&e, "bio-1", "b1", false);
    let firsts = [("math-1", m1), ("phys-1", p1), ("bio-1", b1)];
    e.tick(&fx.stub).await.unwrap();
    let posted = |e: &Engine| {
        firsts
            .iter()
            .filter(|(_, id)| task(e, *id).state == "posted")
            .count()
    };
    assert_eq!(posted(&e), 2, "two seats: one task each from two swarms");
    assert_eq!(
        task(&e, m2).state,
        "queued",
        "still one running task per swarm"
    );
    assert_eq!(fx.stub.posts().len(), 2);
    let (waiting, _) = firsts
        .iter()
        .find(|(_, id)| task(&e, *id).state == "queued")
        .unwrap();
    let members = e.store.swarm_job(waiting).unwrap().unwrap().members_json;
    assert!(members.contains("\"seats_left\":0"), "{members}");

    // The seller claimed both: its next beat (newer than both awards) says no seat is free.
    *fx.stub.seats.lock().unwrap() = Some((2, 0));
    fx.at(T0 + 60);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(posted(&e), 2, "free_slots=0: the third swarm waits");
    // A newer beat shows a seat (the operator raised `slots`): the third swarm's task goes out.
    *fx.stub.seats.lock().unwrap() = Some((3, 1));
    fx.at(T0 + 120);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        posted(&e),
        3,
        "a beat newer than the awards shows a free seat"
    );
    assert_eq!(fx.stub.posts().len(), 3);
}

/// A beat stating `free_slots=0` keeps the seller idle even with nothing running from this buyer;
/// one free seat taken by this buyer's own unclaimed offer leaves none.
#[tokio::test]
async fn a_full_seat_or_an_own_unclaimed_offer_leaves_no_seat() {
    let fx = Fx::new(1, 10);
    *fx.stub.seats.lock().unwrap() = Some((2, 0));
    for (swarm, job) in [("math", "math-1"), ("physics", "phys-1")] {
        fx.swarm(swarm, "public");
        fx.member(0, swarm);
        fx.job(job, swarm, 10_000);
    }
    let e = fx.engine(false);
    let m1 = fx.queue(&e, "math-1", "m1", false);
    let p1 = fx.queue(&e, "phys-1", "p1", false);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(fx.stub.posts().len(), 0, "free_slots=0: nothing posted");
    let why = e
        .store
        .swarm_job("math-1")
        .unwrap()
        .unwrap()
        .idle_reason
        .unwrap();
    assert!(why.contains("1 busy"), "{why}");

    *fx.stub.seats.lock().unwrap() = Some((2, 1));
    fx.at(T0 + 60);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(fx.stub.posts().len(), 1, "one free seat: one task");
    // Unawarded (the stub has not awarded it yet): the beat cannot reflect it.
    for v in fx.stub.jobs.lock().unwrap().values_mut() {
        v.awarded_at = None;
    }
    fx.at(T0 + 120);
    e.tick(&fx.stub).await.unwrap();
    let running = [m1, p1]
        .iter()
        .filter(|&&id| task(&e, id).state == "posted")
        .count();
    assert_eq!(
        running, 1,
        "this buyer's unclaimed offer holds the one free seat"
    );
}

/// §12, §7.5: a private swarm's offers carry no task text or swarm link in public events, its
/// minutes come from the store, and the published tally matches the store.
#[tokio::test]
async fn private_swarm_hides_tasks_and_tally_matches_the_store() {
    use crate::private_content::{builders, wire};
    let fx = Fx::math(1, 10, 10_000, "private");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let a = fx.queue(&e, "math-1", "Prove the secret lemma", false);
    let b = fx.queue(&e, "math-1", "second", false);
    e.tick(&fx.stub).await.unwrap();
    let post = fx.stub.posts()[0].clone();
    assert_eq!(post["visibility"], "private");
    assert_eq!(post["output_category"], "text");
    assert_eq!(
        post["task"], "Prove the secret lemma",
        "no public [swarm:…] link"
    );
    // The private offer the post path signs carries neither the text nor a swarm link publicly.
    let draft = crate::gateway::OfferDraft::new(
        post["task"].as_str().unwrap(),
        "text/plain",
        10,
        T0 + 600,
        fx.seller(0),
    );
    let service = Keys::generate().public_key().to_hex();
    let job = "97".repeat(32);
    let host = wire::HostPolicy {
        git_prefix: "https://git.example/jobs/".into(),
        accepted_mints: vec![MINT.into()],
    };
    let options = builders::OfferOptions {
        visibility: wire::Visibility::Private,
        category: wire::Output::Text,
        service: &service,
        job_id: &job,
        attachments: vec![],
        contribution: None,
    };
    let offer = builders::prepare_offer(&fx.buyer, &draft, options, &host)
        .unwrap()
        .event
        .as_json();
    for secret in ["secret lemma", "[swarm:", "math-1"] {
        assert!(
            !offer.contains(secret),
            "public offer leaks {secret:?}: {offer}"
        );
    }
    let job_id = fx.stub.job_ids()[0].clone();
    // The seller raises its rate before turn 2: the turn is still priced like its session's job.
    for (_, rate) in fx.stub.sellers.lock().unwrap().iter_mut() {
        *rate = 25;
    }
    fx.stub.deliver(&job_id);
    fx.at(T0 + 300);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, a).state, "collected");
    assert_eq!(
        task(&e, b).price_sats,
        Some(10),
        "turn 2 at the session's price"
    );
    // §7.6: a private swarm's second task to a session-capable seller is a `reply` turn on the
    // private job (encrypted by `reply`), not a second public offer.
    assert_eq!(e.store.swarm_sessions("math-1").unwrap().len(), 1);
    let replies = fx.stub.replies.lock().unwrap().clone();
    assert_eq!(replies.len(), 1, "second task goes out as a session turn");
    assert_eq!((replies[0].0.as_str(), replies[0].2), (job_id.as_str(), 2));
    assert_eq!(fx.stub.posts().len(), 1, "no second offer");
    let events = fx.stub.read(0).await.unwrap();
    let world = e.world(&events, T0 + 300).unwrap();
    let row = e.store.swarm_job("math-1").unwrap().unwrap();
    let tally: Value = serde_json::from_str(&e.tally(&row, &world).unwrap()).unwrap();
    let member = &tally["members"][fx.seller(0)];
    assert_eq!(member["tasks_done"], 1);
    // Award T0 → collect T0+300 (5 min), plus the second task running since T0+300 (0 min).
    assert_eq!(member["minutes_today"].as_f64(), Some(5.0));
    let published = fx.stub.published.lock().unwrap().clone();
    let last = published.last().unwrap();
    let update = last
        .tags
        .iter()
        .find(|t| t.first() == Some("update"))
        .unwrap()
        .0[1]
        .clone();
    assert_eq!(serde_json::from_str::<Value>(&update).unwrap(), tally);
}

/// #1475 review r1 L6: a `closed` session row has ended, as `send` reads it: the session of a new
/// job that settles replaces it.
#[tokio::test]
async fn a_settled_new_job_replaces_a_closed_session() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let (a, job_a) = session_open(&fx, &e).await;
    e.store
        .put_swarm_session("math-1", &fx.seller(0), &"cd".repeat(32), 3, "closed", T0 + 100)
        .unwrap();
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, a).state, "collected");
    let s = e
        .store
        .swarm_session("math-1", &fx.seller(0))
        .unwrap()
        .unwrap();
    assert_eq!(
        (s.job_id.as_str(), s.last_turn, s.state.as_str()),
        (job_a.as_str(), 1, "open")
    );
}

/// Seller 0 of `math-1` collected task A at T0+120 with a session-capable claim.
async fn session_open(fx: &Fx, e: &Engine) -> (i64, String) {
    let a = fx.queue(e, "math-1", "a", false);
    e.tick(&fx.stub).await.unwrap();
    let job_a = fx.stub.job_ids()[0].clone();
    fx.stub.deliver(&job_a);
    fx.at(T0 + 120);
    (a, job_a)
}

/// §12, §7.6: the second task to a session-capable seller in one swarm job is a `reply` turn, and
/// its minutes count from the follow-up.
#[tokio::test]
async fn second_task_is_a_reply_turn_counted_from_the_followup() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let (a, job_a) = session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, a).state, "collected");
    assert_eq!(fx.stub.posts().len(), 1, "no second job");
    let replies = fx.stub.replies.lock().unwrap().clone();
    assert_eq!(replies.len(), 1);
    assert_eq!((replies[0].0.as_str(), replies[0].2), (job_a.as_str(), 2));
    let tb = task(&e, b);
    assert_eq!(
        (tb.state.as_str(), tb.turn, tb.session_job_id.as_deref()),
        ("posted", Some(2), Some(job_a.as_str()))
    );
    assert_eq!(tb.followup_id.as_deref(), Some(replies[0].1.as_str()));
    assert_eq!(
        tb.price_sats,
        Some(10),
        "a turn is priced like its session's job"
    );
    fx.at(T0 + 420);
    let world = e.world(&fx.stub.read(0).await.unwrap(), T0 + 420).unwrap();
    // Turn 1: award T0 → collect T0+120. Turn 2: follow-up T0+120 → now T0+420.
    assert_eq!(world.used_secs["math"][&fx.seller(0)], 120 + 300);
    fx.stub.deliver_turn(&replies[0].1);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, b).state, "collected");
    let s = e
        .store
        .swarm_session("math-1", &fx.seller(0))
        .unwrap()
        .unwrap();
    assert_eq!((s.last_turn, s.state.as_str()), (2, "open"));
}

/// §12, §7.6: a `fresh` task, a non-session claim and a dead session each produce a new one-off job.
#[tokio::test]
async fn fresh_non_session_and_dead_session_each_post_a_one_off_job() {
    // fresh
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    session_open(&fx, &e).await;
    fx.queue(&e, "math-1", "fresh one", true);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        (fx.stub.posts().len(), fx.stub.replies.lock().unwrap().len()),
        (2, 0),
        "fresh"
    );
    // a claim that did not advertise sessions
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(true);
    session_open(&fx, &e).await;
    fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        (fx.stub.posts().len(), fx.stub.replies.lock().unwrap().len()),
        (2, 0),
        "non-session claim"
    );
    assert!(e.store.swarm_sessions("math-1").unwrap().is_empty());
    // a dead session: the reply is refused, the task goes back to the queue and out as a new job
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    fx.stub.refuse_reply.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, b).state, "queued");
    assert!(task(&e, b).outcome.unwrap().contains("requeued"));
    assert_eq!(
        e.store
            .swarm_session("math-1", &fx.seller(0))
            .unwrap()
            .unwrap()
            .state,
        "dead"
    );
    fx.at(T0 + 180);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(fx.stub.posts().len(), 2, "dead session");
    let tb = task(&e, b);
    assert_eq!((tb.state.as_str(), tb.turn), ("posted", None));
}

/// §7.6: a task shorter than [`MIN_SESSION_TURN_SECS`] to a member with a live session goes out as a
/// one-off job (the seller could not start it as a turn); a 3600 s task is still a session turn.
#[tokio::test]
async fn a_short_task_skips_the_live_session_and_a_long_one_uses_it() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    session_open(&fx, &e).await;
    let short = NewTask {
        text: "short".into(),
        duration_secs: 600,
        max_sats: 100,
        ..NewTask::default()
    };
    let b = e
        .store
        .queue_swarm_task("math-1", &short, "agent", T0 as i64)
        .unwrap();
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        (fx.stub.posts().len(), fx.stub.replies.lock().unwrap().len()),
        (2, 0)
    );
    assert_eq!(
        (task(&e, b).state.as_str(), task(&e, b).turn),
        ("posted", None)
    );
    fx.stub.deliver(task(&e, b).job_id.as_deref().unwrap());
    fx.at(T0 + 240);
    let long = NewTask {
        text: "long".into(),
        duration_secs: 3_600,
        ..short
    };
    let c = e
        .store
        .queue_swarm_task("math-1", &long, "agent", T0 as i64)
        .unwrap();
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, b).state, "collected");
    assert_eq!(
        (fx.stub.posts().len(), fx.stub.replies.lock().unwrap().len()),
        (2, 1)
    );
    assert_eq!(
        (task(&e, c).state.as_str(), task(&e, c).turn),
        ("posted", Some(2))
    );
}

/// A task too short to be a session turn goes out as a new job, so it is priced at the member's
/// CURRENT rate, not the session job's price (which only a real turn carries). RED ON REVERT: price
/// every non-fresh task with the session's price and this job goes out at the stale 10 sats, which
/// a seller now asking 25 declines.
#[tokio::test]
async fn a_short_task_beside_a_live_session_is_priced_at_the_current_rate() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    session_open(&fx, &e).await;
    for (_, rate) in fx.stub.sellers.lock().unwrap().iter_mut() {
        *rate = 25;
    }
    let short = NewTask {
        text: "short".into(),
        duration_secs: 600,
        max_sats: 100,
        ..NewTask::default()
    };
    let b = e
        .store
        .queue_swarm_task("math-1", &short, "agent", T0 as i64)
        .unwrap();
    e.tick(&fx.stub).await.unwrap();
    let posts = fx.stub.posts();
    assert_eq!(
        (posts.len(), fx.stub.replies.lock().unwrap().len()),
        (2, 0),
        "a one-off job, not a turn"
    );
    assert_eq!(posts[1]["amount_sats"].as_u64(), Some(25), "{}", posts[1]);
    assert_eq!(task(&e, b).price_sats, Some(25));
}

/// §12, §7.6, §8: closing the swarm job stops posting, lets the in-flight turn settle, then closes
/// its sessions.
#[tokio::test]
async fn closing_the_swarm_job_closes_its_sessions() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let (_, job_a) = session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let c = fx.queue(&e, "math-1", "c", false);
    // swarm_job_close: status + drop the queue (the RPC's two store writes).
    e.store
        .set_swarm_job_status("math-1", "completed", Some("done"), (T0 + 130) as i64)
        .unwrap();
    e.store
        .drop_queued_swarm_tasks("math-1", (T0 + 130) as i64)
        .unwrap();
    fx.at(T0 + 200);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, c).state, "dropped");
    assert!(
        fx.stub.closes.lock().unwrap().is_empty(),
        "the running turn settles first"
    );
    let last = fx.stub.published.lock().unwrap().last().cloned().unwrap();
    assert!(last.tags.iter().any(|t| t.0 == ["status", "completed"]));
    assert!(last.tags.iter().any(|t| t.0 == ["result", "done"]));
    let fid = task(&e, b).followup_id.unwrap();
    fx.stub.deliver_turn(&fid);
    fx.at(T0 + 260);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        task(&e, b).state,
        "collected",
        "in-flight tasks still settle"
    );
    assert_eq!(*fx.stub.closes.lock().unwrap(), vec![job_a]);
    assert_eq!(
        e.store
            .swarm_session("math-1", &fx.seller(0))
            .unwrap()
            .unwrap()
            .state,
        "closed"
    );
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(fx.stub.closes.lock().unwrap().len(), 1, "closed once");
    assert_eq!(fx.stub.posts().len(), 1);
}

/// A v9 store opened by this build gains the swarm tables and stamps v10; a fresh store is empty.
#[test]
fn store_v9_upgrades_to_v10_additively() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("buyer.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE buyer_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO buyer_meta VALUES ('schema_version', '9');",
        )
        .unwrap();
    let store = BuyerStore::open(&path).unwrap();
    assert_eq!(
        store.health().unwrap().schema_version,
        crate::buyer::store::SCHEMA_VERSION
    );
    assert!(store.swarm_jobs(None, false).unwrap().is_empty());
    let id = store
        .queue_swarm_task(
            "j",
            &NewTask {
                text: "t".into(),
                duration_secs: 300,
                ..NewTask::default()
            },
            "agent",
            1,
        )
        .unwrap();
    assert_eq!(store.swarm_task(id).unwrap().unwrap().state, "queued");
}

#[test]
fn own_d_accepts_own_addresses_only() {
    let me = "ab".repeat(32);
    let other = "cd".repeat(32);
    assert_eq!(own_d("math", SWARM_KIND, &me).unwrap(), "math");
    assert_eq!(
        own_d(&format!("{me}/math"), SWARM_KIND, &me).unwrap(),
        "math"
    );
    assert_eq!(
        own_d(&format!("30344:{me}:math"), SWARM_KIND, &me).unwrap(),
        "math"
    );
    assert!(own_d(&format!("{other}/math"), SWARM_KIND, &me).is_err());
    assert!(own_d("Math!", SWARM_KIND, &me).is_err());
}

/// §12 PR 4 default-off: with `[swarm]` unset the daemon starts no engine and answers every
/// `swarm_*` method exactly as any unknown method; with it on, the same call reaches the engine.
#[tokio::test]
async fn default_off_daemon_starts_no_engine_and_knows_no_swarm_method() {
    use nostr_relay_builder::prelude::{LocalRelay, RelayBuilder};
    let relay = LocalRelay::new(RelayBuilder::default());
    relay.run().await.unwrap();
    for enabled in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mut home = crate::home::bootstrap(root.path()).unwrap();
        home.config.relay_url = relay.url().await.to_string();
        assert!(!home.config.swarm.enabled, "default off");
        home.config.swarm.enabled = enabled;
        let (_lock, context, _socket) = bootstrap(home).await.unwrap();
        assert!(
            engine_for(&context, String::new()).sessions,
            "default [sessions]: the engine sends session turns"
        );
        assert_eq!(
            spawn(context.clone()),
            enabled,
            "engine started iff enabled"
        );
        for method in METHODS {
            let r = dispatch(
                &context,
                protocol::Request {
                    method: (*method).into(),
                    params: json!({"swarm_job": "x"}),
                    id: json!(1),
                },
            )
            .await;
            let error = r.error.expect("no swarm state in a fresh home");
            if enabled {
                assert_ne!(
                    error.code, CODE_METHOD_NOT_FOUND,
                    "{method}: {}",
                    error.message
                );
            } else {
                assert_eq!(error.code, CODE_METHOD_NOT_FOUND, "{method}");
                assert_eq!(error.message, format!("unknown method: {method}"));
            }
        }
        assert!(context.store.swarm_jobs(None, false).unwrap().is_empty());
    }
}

/// `swarm_job_status` says where a running task stands and how old each seller's announcement is,
/// so a check-in can tell "no claim yet" (and a seat that has gone quiet) from "awarded, working".
#[tokio::test]
async fn status_shows_each_running_task_stage_and_each_seller_announcement_age() {
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(false);
    let id = fx.queue(&e, "math-1", "t1", false);
    fx.at(T0);
    e.tick(&fx.stub).await.unwrap();
    let posted = task(&e, id);
    assert_eq!(posted.state, "posted");
    assert_eq!(
        posted.awarded_at_unix, None,
        "harness check: the award is read on the next tick"
    );
    assert_eq!(local_award(&e.store, &posted), LocalAward::default());
    let view = running_view(&posted, LocalAward::default(), Ledger::Open, T0 + 40);
    assert_eq!(view["stage"], "awaiting_claim", "{view}");
    assert_eq!(view["stage_secs"], 40, "{view}");

    let members = e.store.swarm_job("math-1").unwrap().unwrap().members_json;
    let members = members_view(&members, T0 + 45);
    let hb = &members[0]["heartbeat"];
    assert_eq!(hb["announced_at_unix"], T0, "{members}");
    assert_eq!(hb["observed_at_unix"], T0, "the tick at T0 took the snapshot: {members}");
    assert_eq!(hb["announced_secs_ago"], 0, "aged as of the snapshot: {members}");
    assert_eq!(hb["checked_secs_ago"], 45, "{members}");

    // Before the engine copies the award over, the buyer's own tables already know: a pinned
    // award attempt reads "awarding", the committed award row reads "awarded" from its own time.
    let job_id = posted.job_id.clone().expect("harness check: posted with a job id");
    let attempt = crate::buyer::store::AwardAttempt {
        job_id: job_id.clone(),
        claim_id: "c".repeat(64),
        seller_pubkey: "s".repeat(64),
        award_event_id: "a".repeat(64),
        event_json: "{}".into(),
        amount_sats: 10,
        quoted_mints_json: "[]".into(),
        offer_deadline_unix: (T0 + 600) as i64,
        send_count: 0,
        relay_url: "wss://relay.invalid".into(),
        state: crate::buyer::store::AttemptState::Pending,
        detail: None,
    };
    e.store.begin_award_attempt(&attempt, (T0 + 10) as i64).unwrap();
    let local = local_award(&e.store, &posted);
    assert_eq!(local, LocalAward { awarded_at: None, awarding: true });
    let view = running_view(&posted, local, Ledger::Open, T0 + 40);
    assert_eq!(view["stage"], "awarding", "{view}");
    e.store
        .record_award(&job_id, &attempt.claim_id, &attempt.award_event_id, &attempt.seller_pubkey, 10, (T0 + 20) as i64)
        .unwrap();
    let local = local_award(&e.store, &posted);
    assert_eq!(local.awarded_at, Some(T0 + 20));
    let view = running_view(&posted, local, Ledger::Open, T0 + 90);
    assert_eq!(view["stage"], "awarded", "{view}");
    assert_eq!(view["stage_secs"], 70, "from the award row's time: {view}");
    assert_eq!(view["awarded_at_unix"], T0 + 20, "{view}");

    // Once the task row carries the award, it wins, and the stage is timed from it — not from the
    // post (T0) — so a wrong timestamp would show here.
    e.store.set_swarm_task_awarded(id, T0 + 30).unwrap();
    let awarded = task(&e, id);
    assert_eq!(local_award(&e.store, &awarded), LocalAward::default(), "no store read once synced");
    let view = running_view(&awarded, LocalAward::default(), Ledger::Open, T0 + 90);
    assert_eq!(view["stage"], "awarded", "{view}");
    assert_eq!(view["stage_secs"], 60, "{view}");
}

/// Every stage, the timestamp each is measured from, and the edges (no timestamp, a clock behind).
#[tokio::test]
async fn running_view_names_every_stage_from_the_right_timestamp() {
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(false);
    let id = fx.queue(&e, "math-1", "t1", false);
    fx.at(T0);
    e.tick(&fx.stub).await.unwrap();
    let base = TaskRow { awarded_at_unix: None, posted_at_unix: Some(T0), ..task(&e, id) };
    let none = LocalAward::default();
    let at = |t: &TaskRow, now: u64| running_view(t, none, Ledger::Open, now);

    let posting = TaskRow { job_id: None, ..base.clone() };
    assert_eq!(at(&posting, T0 + 7)["stage"], "posting");
    assert_eq!(at(&posting, T0 + 7)["stage_secs"], 7);

    let pending = TaskRow {
        turn: Some(2),
        session_job_id: Some("j".repeat(64)),
        followup_id: None,
        ..base.clone()
    };
    assert_eq!(at(&pending, T0 + 35)["stage"], "turn_pending");
    assert_eq!(at(&pending, T0 + 35)["stage_secs"], 35, "timed from the claim, not null");
    let sent = TaskRow { followup_id: Some("f".repeat(64)), ..pending.clone() };
    assert_eq!(at(&sent, T0 + 50)["stage"], "turn_sent");
    assert_eq!(at(&sent, T0 + 50)["stage_secs"], 50);
    // A session turn ignores any award fields.
    let sent_awarded = TaskRow { awarded_at_unix: Some(T0 + 1), ..sent.clone() };
    assert_eq!(at(&sent_awarded, T0 + 50)["stage"], "turn_sent");
    // A turn number without a session job is not a session turn (as in settle_one).
    let malformed = TaskRow { session_job_id: None, ..pending.clone() };
    assert_eq!(at(&malformed, T0 + 5)["stage"], "awaiting_claim");

    // No timestamp: no duration. A clock behind the stamp: zero, never an underflow.
    let unstamped = TaskRow { posted_at_unix: None, ..base.clone() };
    assert!(at(&unstamped, T0 + 5)["stage_secs"].is_null());
    assert_eq!(at(&base, T0 - 30)["stage_secs"], 0);
}

/// A running task the buyer's ledger already settled or released reads `settled` or `released` in
/// status before the engine copies that onto the task row. The 0.8.2 soak showed `turn_sent` after
/// get_job said the turn was settled and paid, and a released job as still running. Turn ≥ 2 is read
/// off its turn row; turn 1 off its award plus its reservation or free-collect record, as the engine's
/// settle pass reads them.
#[tokio::test]
async fn status_reads_settled_and_released_tasks_off_the_ledger_before_the_engine_copies_them() {
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(false);
    let id = fx.queue(&e, "math-1", "t1", false);
    fx.at(T0);
    e.tick(&fx.stub).await.unwrap();
    let posted = task(&e, id);
    let job_id = posted.job_id.clone().expect("harness check: posted with a job id");
    let no_free = |_: &str| false;
    let stage = |t: &TaskRow, ledger: Ledger| {
        running_view(t, LocalAward::default(), ledger, T0 + 40)
    };
    assert_eq!(ledger(&e.store, &posted, no_free), Ledger::Open);

    // Turn 1, paid: the award row and a spent reservation. The task row still says `posted`.
    let now = (T0 + 20) as i64;
    e.store.reserve(&job_id, 10, 1_000_000, now).unwrap();
    e.store
        .record_award(&job_id, &"c".repeat(64), &"a".repeat(64), &"s".repeat(64), 10, now)
        .unwrap();
    assert_eq!(ledger(&e.store, &posted, no_free), Ledger::Open, "awarded and reserved: in flight");
    e.store.convert_to_spent(&job_id, 10, now + 10).unwrap();
    assert_eq!(task(&e, id).state, "posted", "harness check: the engine has not copied it yet");
    let paid = ledger(&e.store, &posted, no_free);
    assert_eq!(paid, Ledger::Settled);
    let view = stage(&posted, paid);
    assert_eq!(view["stage"], "settled", "{view}");
    assert!(view["stage_secs"].is_null(), "the ledger keeps no time for it: {view}");

    // Turn 1, released (the seller failed it after the claim): `released`, award or not.
    let failed = TaskRow { job_id: Some("b".repeat(64)), ..posted.clone() };
    e.store.reserve(&"b".repeat(64), 10, 1_000_000, now).unwrap();
    assert_eq!(ledger(&e.store, &failed, no_free), Ledger::Open);
    e.store.release(&"b".repeat(64), now + 5).unwrap();
    let released = ledger(&e.store, &failed, no_free);
    assert_eq!(released, Ledger::Released);
    assert_eq!(stage(&failed, released)["stage"], "released");

    // A free job has no reservation: its free-collect record settles it, once awarded.
    let free_id = "d".repeat(64);
    let free = TaskRow { job_id: Some(free_id.clone()), ..posted.clone() };
    let is_free = |j: &str| j == free_id;
    assert_eq!(ledger(&e.store, &free, is_free), Ledger::Open, "no award: not the engine's settle");
    e.store
        .record_award(&free_id, &"c".repeat(64), &"e".repeat(64), &"s".repeat(64), 0, now)
        .unwrap();
    assert_eq!(ledger(&e.store, &free, is_free), Ledger::Settled);

    // Session turns, by their turn row. A sent turn stays `turn_sent`. One live row per turn
    // number: each case gets its own turn.
    let turn = |fid: &str, n: u32, state: &str| {
        e.store.put_turn(fid, &job_id, n, "{}", 10, T0 + 600, now).unwrap();
        e.store.set_turn_state(fid, state, None, now).unwrap();
        TaskRow {
            turn: Some(n),
            session_job_id: Some(job_id.clone()),
            followup_id: Some(fid.to_owned()),
            job_id: None,
            ..posted.clone()
        }
    };
    let sent = turn(&"1".repeat(64), 2, "sent");
    assert_eq!(ledger(&e.store, &sent, no_free), Ledger::Open);
    assert_eq!(stage(&sent, Ledger::Open)["stage"], "turn_sent");
    e.store.set_turn_state(&"1".repeat(64), "collected", None, now).unwrap();
    let settled = ledger(&e.store, &sent, no_free);
    assert_eq!(settled, Ledger::Settled);
    assert_eq!(stage(&sent, settled)["stage"], "settled");
    for (n, state) in [(3, "no_response"), (4, "refused")] {
        let t = turn(&format!("{n:064x}"), n, state);
        let l = ledger(&e.store, &t, no_free);
        assert_eq!(l, Ledger::Released, "{state}");
        assert_eq!(stage(&t, l)["stage"], "released", "{state}");
    }
    // A turn not sent yet has no row to read.
    let unsent = TaskRow { followup_id: None, ..sent.clone() };
    assert_eq!(ledger(&e.store, &unsent, no_free), Ledger::Open);
}

/// The members snapshot is aged as of when it was taken, so a snapshot that stopped updating (job
/// closed, relay unreadable) never makes a healthy seller look quiet.
#[test]
fn members_view_ages_announcements_as_of_the_snapshot() {
    let snapshot = format!(
        r#"[{{"seller":"a","heartbeat":{{"accepting":true,"announced_at_unix":{a},"observed_at_unix":{o}}}}},
            {{"seller":"b","heartbeat":null}},
            {{"seller":"c","heartbeat":{{"accepting":true,"announced_at_unix":{f},"observed_at_unix":{o}}}}}]"#,
        a = T0 - 120,
        f = T0 + 60,
        o = T0
    );
    // An hour after the last snapshot: the ad was 120 s old when seen; the snapshot is an hour old.
    let view = members_view(&snapshot, T0 + 3_600);
    assert_eq!(view[0]["heartbeat"]["announced_secs_ago"], 120, "{view}");
    assert_eq!(view[0]["heartbeat"]["checked_secs_ago"], 3_600, "{view}");
    assert!(view[1]["heartbeat"].is_null(), "no announcement stays null: {view}");
    assert_eq!(view[2]["heartbeat"]["announced_secs_ago"], 0, "future-dated: zero, no underflow");
    // A snapshot from a build without the fields is shown as it is.
    let old = members_view(r#"[{"seller":"s","heartbeat":{"accepting":true,"announced_at_unix":5}}]"#, T0);
    assert!(old[0]["heartbeat"].get("announced_secs_ago").is_none(), "{old}");
}

/// A task queued with no `duration_secs` (as the swarm procedure queues them)
/// to run until the swarm job ends.
fn until_end(text: &str) -> NewTask {
    NewTask {
        text: text.into(),
        max_sats: 100,
        ..NewTask::default()
    }
}

/// A task with no `duration_secs` gets an offer deadline at the swarm job's `ends`, so the deadline
/// a seller reads in the offer matches the job window it is working in (a fixed 900 s slot gave
/// members ~9 of the ~50 minutes the job still had). The member's minutes left cap it.
#[tokio::test]
async fn a_task_without_duration_runs_until_the_job_ends() {
    // `Fx::job` ends at T0 + 6 h; `Fx::member` offers 120 minutes a day.
    let ends = T0 + 6 * 3_600;
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(false);
    fx.at(ends - 50 * 60);
    let a = e
        .store
        .queue_swarm_task("math-1", &until_end("round 2"), "agent", T0 as i64)
        .unwrap();
    e.tick(&fx.stub).await.unwrap();
    let posts = fx.stub.posts();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0]["deadline_unix"].as_u64(), Some(ends), "{}", posts[0]);
    assert_eq!(task(&e, a).deadline_unix, Some(ends));

    // Far from the end, the member's 120 minutes left bind instead.
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(false);
    fx.at(T0);
    e.store
        .queue_swarm_task("math-1", &until_end("round 1"), "agent", T0 as i64)
        .unwrap();
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(fx.stub.posts()[0]["deadline_unix"].as_u64(), Some(T0 + 120 * 60));

    // An explicit duration is still honoured as given.
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(false);
    fx.at(T0);
    let fixed = NewTask {
        duration_secs: 900,
        ..until_end("fixed")
    };
    e.store
        .queue_swarm_task("math-1", &fixed, "agent", T0 as i64)
        .unwrap();
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(fx.stub.posts()[0]["deadline_unix"].as_u64(), Some(T0 + 900));
}

/// A later round sent as a session turn gets the same window: its follow-up deadline runs to the
/// swarm job's end, not a fixed slot.
#[tokio::test]
async fn a_session_turn_without_duration_runs_until_the_job_ends() {
    let ends = T0 + 6 * 3_600;
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    session_open(&fx, &e).await;
    let now = ends - 50 * 60;
    fx.at(now);
    let b = e
        .store
        .queue_swarm_task("math-1", &until_end("round 2"), "agent", T0 as i64)
        .unwrap();
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(fx.stub.posts().len(), 1, "a turn, not a second job");
    assert_eq!(task(&e, b).turn, Some(2));
    assert_eq!(task(&e, b).deadline_unix, Some(ends));
    assert_eq!(*fx.stub.reply_secs.lock().unwrap(), vec![ends - now]);
}

/// Omitting `duration_secs` is accepted (it means "until the job ends"); a short explicit one is not.
#[test]
fn check_task_accepts_an_omitted_duration_and_refuses_a_short_one() {
    let t: NewTask = serde_json::from_value(json!({"text": "t", "max_sats": 1})).unwrap();
    assert_eq!(t.duration_secs, 0);
    check_task(&t).unwrap();
    let short = NewTask {
        duration_secs: MIN_TASK_SECS - 1,
        ..t
    };
    assert!(check_task(&short).unwrap_err().contains("omitted"));
}

/// 0.8.2 failure-path soak: a refused turn 2 (an answer over the inline cap) made the engine mark
/// the session dead, so the next same-job task silently became a new job and lost the session,
/// while the seller kept it parked for a retry. A refused turn now leaves the session open at its
/// last settled turn and the next task is the same turn of the same job.
/// Red-on-revert: call `session_dead` for every failed turn and `c` is posted as a new job.
#[tokio::test]
async fn a_refused_turn_keeps_the_session_and_the_next_task_rides_it() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let (_a, job_a) = session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let tb = task(&e, b);
    assert_eq!(
        (tb.state.as_str(), tb.turn, tb.session_job_id.as_deref()),
        ("posted", Some(2), Some(job_a.as_str()))
    );
    fx.stub
        .refuse_turn(tb.followup_id.as_deref().unwrap(), true);
    let c = fx.queue(&e, "math-1", "c", false);
    fx.at(T0 + 200);
    e.tick(&fx.stub).await.unwrap();
    e.tick(&fx.stub).await.unwrap();
    let tb = task(&e, b);
    assert_eq!(tb.state, "failed");
    assert_eq!(
        tb.outcome.as_deref(),
        Some("turn 2: refused — delivery_failed: answer over the inline cap")
    );
    let s = e
        .store
        .swarm_session("math-1", &fx.seller(0))
        .unwrap()
        .unwrap();
    assert_eq!(
        (s.state.as_str(), s.last_turn),
        ("open", 1),
        "still open at turn 1"
    );
    let tc = task(&e, c);
    assert_eq!(
        (tc.state.as_str(), tc.turn, tc.session_job_id.as_deref()),
        ("posted", Some(2), Some(job_a.as_str())),
        "the same job, turn 2 again"
    );
    assert_eq!(fx.stub.posts().len(), 1, "no new job");
    let replies = fx.stub.replies.lock().unwrap().clone();
    assert_eq!(replies.len(), 2);
    assert!(
        replies.iter().all(|r| r.0 == job_a && r.2 == 2),
        "{replies:?}"
    );
    // It settles in the same session, which then moves on to turn 2.
    fx.stub.deliver_turn(tc.followup_id.as_deref().unwrap());
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, c).state, "collected");
    let s = e
        .store
        .swarm_session("math-1", &fx.seller(0))
        .unwrap()
        .unwrap();
    assert_eq!(
        (s.state.as_str(), s.last_turn, s.job_id.as_str()),
        ("open", 2, job_a.as_str())
    );
}

/// rc1 failure-path replay: on a private job the seller's reason text is a relay read that can lag
/// the refusal, so the engine wrote the bare `turn 2: refused — delivery_failed` and never looked
/// again, while `get_job` later showed the full reason. A released task's outcome now takes the
/// reason once it is readable, within [`REASON_WAIT_SECS`] of the failure.
/// Red-on-revert: drop the `refresh_reason` pass in `settle` and the outcome stays bare.
#[tokio::test]
async fn a_refused_turns_outcome_takes_the_sellers_reason_when_it_arrives_late() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let (_a, _job_a) = session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let fid = task(&e, b).followup_id.unwrap();
    fx.stub
        .refuse_turn_saying(&fid, true, "turn 2: refused — delivery_failed");
    fx.at(T0 + 200);
    e.tick(&fx.stub).await.unwrap();
    let tb = task(&e, b);
    assert_eq!(
        (tb.state.as_str(), tb.outcome.as_deref()),
        ("failed", Some("turn 2: refused — delivery_failed"))
    );
    fx.stub.refuse_turn(&fid, true);
    fx.at(T0 + 320);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        task(&e, b).outcome.as_deref(),
        Some("turn 2: refused — delivery_failed: answer over the inline cap")
    );
    // A reason that does not extend the outcome never replaces it.
    fx.stub.refuse_turn_saying(&fid, true, "turn 2: refused");
    fx.at(T0 + 330);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        task(&e, b).outcome.as_deref(),
        Some("turn 2: refused — delivery_failed: answer over the inline cap")
    );
}

/// PR #1485 r1 L1: a released turn-1 job (here a noted new job) takes the late reason the same way,
/// and keeps its new-job note. Red-on-revert: drop the `io.task` arm of `refresh_reason`.
#[tokio::test]
async fn a_released_noted_new_job_takes_the_late_reason_and_keeps_its_note() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let (_a, _job_a) = session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    fx.stub
        .refuse_turn(task(&e, b).followup_id.as_deref().unwrap(), false);
    let c = fx.queue(&e, "math-1", "c", false);
    fx.at(T0 + 200);
    e.tick(&fx.stub).await.unwrap();
    e.tick(&fx.stub).await.unwrap();
    let tc = task(&e, c);
    let note = tc.new_job_note.clone().expect("a noted new job");
    let job_c = tc.job_id.clone().unwrap();
    let bare = "released: the seller reported a failure — delivery_failed";
    fx.stub.fail_job_saying(&job_c, bare);
    fx.at(T0 + 300);
    e.tick(&fx.stub).await.unwrap();
    let tc = task(&e, c);
    assert_eq!(
        (tc.state.as_str(), tc.outcome.clone()),
        ("failed", Some(noted(bare, Some(&note))))
    );
    let full = format!("{bare}: answer over the inline cap");
    fx.stub.fail_job_saying(&job_c, &full);
    fx.at(T0 + 330);
    e.tick(&fx.stub).await.unwrap();
    let tc = task(&e, c);
    assert_eq!(tc.outcome, Some(noted(&full, Some(&note))));
    assert_eq!(
        (tc.state.as_str(), tc.new_job_note.as_deref()),
        ("failed", Some(note.as_str()))
    );
}

/// The late look is bounded: a reason that only becomes readable after [`REASON_WAIT_SECS`] leaves
/// the outcome as it was (the engine stops reading failures that old).
#[tokio::test]
async fn a_refused_turns_reason_is_not_looked_for_after_the_wait() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let (_a, _job_a) = session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let fid = task(&e, b).followup_id.unwrap();
    fx.stub
        .refuse_turn_saying(&fid, true, "turn 2: refused — delivery_failed");
    fx.at(T0 + 200);
    e.tick(&fx.stub).await.unwrap();
    fx.stub.refuse_turn(&fid, true);
    fx.at(T0 + 200 + REASON_WAIT_SECS + 1);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        task(&e, b).outcome.as_deref(),
        Some("turn 2: refused — delivery_failed")
    );
}

/// A turn whose session the seller ended (`session_expired`) still ends it, and the next task that
/// would have ridden it goes out as a new job whose outcome says so, before and after it settles.
#[tokio::test]
async fn a_session_the_seller_ended_sends_the_next_task_as_a_noted_new_job() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let (_a, job_a) = session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    fx.stub
        .refuse_turn(task(&e, b).followup_id.as_deref().unwrap(), false);
    let c = fx.queue(&e, "math-1", "c", false);
    fx.at(T0 + 200);
    e.tick(&fx.stub).await.unwrap();
    e.tick(&fx.stub).await.unwrap();
    let s = e
        .store
        .swarm_session("math-1", &fx.seller(0))
        .unwrap()
        .unwrap();
    assert_eq!(s.state, "dead");
    let tc = task(&e, c);
    assert_eq!(
        (tc.state.as_str(), tc.turn),
        ("posted", None),
        "a new job, turn 1"
    );
    assert_eq!(fx.stub.posts().len(), 2);
    let note = format!(
        "new job: the session with this seller (job {job_a}, turn 1) had ended, its last turn \
         failed or expired; this task is turn 1 of a new job with no earlier context"
    );
    assert_eq!(tc.outcome.as_deref(), Some(note.as_str()));
    let job_c = tc.job_id.clone().unwrap();
    fx.stub.deliver(&job_c);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        task(&e, c).outcome.as_deref(),
        Some(format!("collected ({note})").as_str()),
        "the note survives the settle"
    );
    assert_eq!(task(&e, c).new_job_note.as_deref(), Some(note.as_str()));
}

/// #1475 review (advisor-2 r1) M4: a seller whose parked session keeps failing the same turn must
/// not fail the rest of the queue. After [`SESSION_TURN_MAX_FAILURES`] failures of one turn the
/// session is ended and the next task goes out as a noted new job.
/// Red-on-revert: keep the session open on every refused turn and `d` is a third try of turn 2.
#[tokio::test]
async fn a_turn_refused_twice_ends_the_session_and_the_next_task_is_a_new_job() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let (_a, job_a) = session_open(&fx, &e).await;
    let mut at = T0 + 200;
    for text in ["b", "c"] {
        let id = fx.queue(&e, "math-1", text, false);
        e.tick(&fx.stub).await.unwrap();
        let t = task(&e, id);
        assert_eq!(
            (t.turn, t.session_job_id.as_deref()),
            (Some(2), Some(job_a.as_str())),
            "{text}: turn 2 of the session"
        );
        fx.stub.refuse_turn(t.followup_id.as_deref().unwrap(), true);
        fx.at(at);
        at += 100;
        e.tick(&fx.stub).await.unwrap();
        assert_eq!(task(&e, id).state, "failed", "{text}");
    }
    let s = e
        .store
        .swarm_session("math-1", &fx.seller(0))
        .unwrap()
        .unwrap();
    assert_eq!(s.state, "dead", "two failures of turn 2 end it");
    let d = fx.queue(&e, "math-1", "d", false);
    e.tick(&fx.stub).await.unwrap();
    let td = task(&e, d);
    assert_eq!((td.state.as_str(), td.turn), ("posted", None), "a new job");
    assert!(
        td.new_job_note
            .as_deref()
            .is_some_and(|n| n.starts_with(NEW_JOB_NOTE)),
        "{td:?}"
    );
    assert_eq!(fx.stub.posts().len(), 2);
}

/// A seller whose claim offers no session delivers turn 1 without opening one: every later task to
/// it goes out as a new job, and its outcome says so (it used to go out with no note). Its first
/// task and a fresh task have no note. Red-on-revert: drop `unopened_session` from `send`.
#[tokio::test]
async fn a_seller_without_sessions_gets_noted_new_jobs() {
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(true);
    let (a, job_a) = session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let ta = task(&e, a);
    assert_eq!(
        (ta.state.as_str(), ta.outcome.as_deref(), ta.new_job_note),
        ("collected", Some("collected"), None),
        "the first task to a seller has no note"
    );
    assert_eq!(
        e.store.swarm_session("math-1", &fx.seller(0)).unwrap(),
        None,
        "no session opened"
    );
    let tb = task(&e, b);
    assert_eq!((tb.state.as_str(), tb.turn), ("posted", None), "a new job");
    assert_eq!(fx.stub.posts().len(), 2);
    let note = format!(
        "new job: this seller's earlier job ({job_a}) was collected without opening a session \
         (its claim offered none, or sessions were off); this task is turn 1 of a new job with no \
         earlier context"
    );
    assert_eq!(tb.new_job_note.as_deref(), Some(note.as_str()));
    assert_eq!(tb.outcome.as_deref(), Some(note.as_str()));
    // A fresh task asks for a new job: no note.
    fx.stub.deliver(tb.job_id.as_deref().unwrap());
    fx.at(T0 + 240);
    let c = fx.queue(&e, "math-1", "c", true);
    e.tick(&fx.stub).await.unwrap();
    let tc = task(&e, c);
    assert_eq!(
        (tc.state.as_str(), tc.new_job_note.as_deref()),
        ("posted", None),
        "{tc:?}"
    );
    // Several earlier jobs: the note names the latest (c), not the first (a).
    let job_c = tc.job_id.clone().unwrap();
    fx.stub.deliver(&job_c);
    fx.at(T0 + 480);
    let d = fx.queue(&e, "math-1", "d", false);
    e.tick(&fx.stub).await.unwrap();
    let note = task(&e, d).new_job_note.unwrap_or_default();
    assert!(note.contains(&format!("earlier job ({job_c})")), "{note}");
}

/// A seller whose first job expired (or failed) before any session opened: the next task goes out
/// as a new job and says so, instead of a silent turn 1. Red-on-revert: drop
/// `unopened_session` from `send`.
#[tokio::test]
async fn a_task_after_an_expired_first_job_is_a_noted_new_job() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let a = fx.queue(&e, "math-1", "a", false);
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let job_a = task(&e, a).job_id.unwrap();
    assert_eq!(task(&e, b).state, "queued");
    fx.at(T0 + MIN_SESSION_TURN_SECS + EXPIRED_GRACE_SECS + 1);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, a).state, "failed");
    assert_eq!(
        e.store.swarm_session("math-1", &fx.seller(0)).unwrap(),
        None,
        "no session ever opened"
    );
    let tb = task(&e, b);
    assert_eq!((tb.state.as_str(), tb.turn), ("posted", None), "a new job");
    let note = format!(
        "new job: this seller's earlier job ({job_a}) failed or expired before a session opened; \
         this task is turn 1 of a new job with no earlier context"
    );
    assert_eq!(tb.new_job_note.as_deref(), Some(note.as_str()), "{tb:?}");
}

/// The seller's beat frees it while its first job is still undelivered past the deadline: the next
/// task goes out as a new job and says why no session is open.
#[tokio::test]
async fn a_task_sent_while_the_first_job_is_overdue_is_a_noted_new_job() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    *fx.stub.seats.lock().unwrap() = Some((1, 1));
    let e = fx.engine(true);
    let a = fx.queue(&e, "math-1", "a", false);
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let ta = task(&e, a);
    let job_a = ta.job_id.clone().unwrap();
    fx.at(ta.deadline_unix.unwrap() + 120);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, a).state, "posted", "still collectable");
    let tb = task(&e, b);
    assert_eq!((tb.state.as_str(), tb.turn), ("posted", None), "a new job");
    let note = format!(
        "new job: this seller's earlier job ({job_a}) had not delivered by its deadline when this \
         task was sent (it was still collectable), so no session was open; this task is turn 1 of a \
         new job with no earlier context"
    );
    assert_eq!(tb.new_job_note.as_deref(), Some(note.as_str()), "{tb:?}");
}

/// #1488 advisor-2 r1 M1: a session-capable seller whose first job expired, then delivered late
/// inside the pay window, opened no session: the next task's note says it was delivered late, not
/// that the claim offered no session. Red-on-revert: drop the `LATE_DELIVERED` arm.
#[tokio::test]
async fn a_task_after_a_late_delivered_first_job_says_it_was_late() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let a = fx.queue(&e, "math-1", "a", false);
    e.tick(&fx.stub).await.unwrap();
    let job_a = task(&e, a).job_id.unwrap();
    fx.at(T0 + MIN_SESSION_TURN_SECS + EXPIRED_GRACE_SECS + 1);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, a).state, "failed");
    fx.stub.deliver(&job_a);
    e.tick(&fx.stub).await.unwrap();
    let ta = task(&e, a);
    assert_eq!(
        (ta.state.as_str(), ta.outcome.as_deref()),
        ("collected", Some(LATE_DELIVERED))
    );
    assert_eq!(
        e.store.swarm_session("math-1", &fx.seller(0)).unwrap(),
        None,
        "a late delivery opens no session"
    );
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let note = format!(
        "new job: this seller's earlier job ({job_a}) was delivered late, after it had failed, so \
         no session opened; this task is turn 1 of a new job with no earlier context"
    );
    assert_eq!(task(&e, b).new_job_note.as_deref(), Some(note.as_str()));
}

/// #1488 advisor-2 r2 nit: an earlier job that was itself a noted new job, then failed and was
/// delivered late, still reads as late (its outcome carries its own note after the late-delivery
/// text). Red-on-revert: compare `prev.outcome` without `unnoted`.
#[tokio::test]
async fn a_noted_new_job_delivered_late_is_named_as_late() {
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(true);
    let (_a, _job_a) = session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let tb = task(&e, b);
    let note_b = tb.new_job_note.clone().expect("b is a noted new job");
    let job_b = tb.job_id.clone().unwrap();
    fx.at(tb.deadline_unix.unwrap() + EXPIRED_GRACE_SECS + 1);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, b).state, "failed");
    fx.stub.deliver(&job_b);
    e.tick(&fx.stub).await.unwrap();
    let tb = task(&e, b);
    let late = format!("{LATE_DELIVERED} ({note_b})");
    assert_eq!(
        (tb.state.as_str(), tb.outcome.as_deref()),
        ("collected", Some(late.as_str()))
    );
    let c = fx.queue(&e, "math-1", "c", false);
    e.tick(&fx.stub).await.unwrap();
    let note = format!(
        "new job: this seller's earlier job ({job_b}) was delivered late, after it had failed, so \
         no session opened; this task is turn 1 of a new job with no earlier context"
    );
    assert_eq!(task(&e, c).new_job_note.as_deref(), Some(note.as_str()));
}

/// #1488 advisor-2 r1 L2: each seller's note names its own earlier job; another seller's job never
/// leaks into it. Red-on-revert: drop the seller filter in `unopened_session`.
#[tokio::test]
async fn the_new_job_note_names_the_same_sellers_earlier_job() {
    let fx = Fx::math(2, 10, 10_000, "public");
    let e = fx.engine(true);
    let first = [
        fx.queue(&e, "math-1", "a", false),
        fx.queue(&e, "math-1", "b", false),
    ];
    e.tick(&fx.stub).await.unwrap();
    let mut by_seller = std::collections::BTreeMap::new();
    for id in first {
        let t = task(&e, id);
        assert_eq!(t.new_job_note, None, "each seller's first task: {t:?}");
        fx.stub.deliver(t.job_id.as_deref().unwrap());
        by_seller.insert(t.seller.clone().unwrap(), t.job_id.unwrap());
    }
    assert_eq!(by_seller.len(), 2, "one task per seller");
    fx.at(T0 + 240);
    let next = [
        fx.queue(&e, "math-1", "c", false),
        fx.queue(&e, "math-1", "d", false),
    ];
    e.tick(&fx.stub).await.unwrap();
    for id in next {
        let t = task(&e, id);
        let own = &by_seller[t.seller.as_deref().unwrap()];
        let note = t.new_job_note.clone().unwrap_or_default();
        assert!(note.contains(&format!("earlier job ({own})")), "{t:?}");
    }
}

/// #1488 advisor-2 r1 L2: a first task that was never posted (no job id) is not an earlier job:
/// the next task to that seller has no note. Red-on-revert: drop `t.job_id.is_some()`.
#[tokio::test]
async fn a_first_task_that_was_never_posted_gives_no_note() {
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(true);
    fx.stub.fail_post.store(true, Ordering::SeqCst);
    let a = fx.queue(&e, "math-1", "a", false);
    let _ = e.tick(&fx.stub).await;
    fx.at(task(&e, a).deadline_unix.unwrap() + 1);
    let _ = e.tick(&fx.stub).await;
    let ta = task(&e, a);
    assert_eq!(
        (ta.state.as_str(), ta.job_id.as_deref()),
        ("failed", None),
        "{ta:?}"
    );
    fx.stub.fail_post.store(false, Ordering::SeqCst);
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    let tb = task(&e, b);
    assert_eq!(
        (tb.state.as_str(), tb.new_job_note.as_deref()),
        ("posted", None),
        "{tb:?}"
    );
}

/// #1475 review (advisor-2 r1) M3/L8: the new-job note lives on the task, not in its outcome text.
/// A task that never fell back gets no note even when an error says `new job: `, and a noted task
/// keeps its note, once, through a failed post, the retry and the settle.
#[tokio::test]
async fn the_new_job_note_is_the_tasks_own_and_survives_a_failed_post() {
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(false);
    fx.stub.fail_post.store(true, Ordering::SeqCst);
    *fx.stub.post_error.lock().unwrap() = "cannot create new job: busy".into();
    let a = fx.queue(&e, "math-1", "a", false);
    let _ = e.tick(&fx.stub).await;
    assert_eq!(
        task(&e, a).outcome.as_deref(),
        Some("post failed: cannot create new job: busy")
    );
    fx.stub.fail_post.store(false, Ordering::SeqCst);
    let _ = e.tick(&fx.stub).await;
    let ta = task(&e, a);
    fx.stub.deliver(ta.job_id.as_deref().unwrap());
    e.tick(&fx.stub).await.unwrap();
    let ta = task(&e, a);
    assert_eq!(ta.outcome.as_deref(), Some("collected"), "no note: {ta:?}");
    assert_eq!(ta.new_job_note, None);

    // A noted task: the note is appended once, whatever stage it is in.
    let note = "new job: the session with this seller had ended";
    assert_eq!(
        noted("post failed: relay down", Some(note)),
        format!("post failed: relay down ({note})")
    );
    let twice = noted(&noted("preparing", Some(note)), Some(note));
    assert_eq!(twice, format!("preparing ({note})"));
    assert_eq!(unnoted(&twice, Some(note)), "preparing");
    assert_eq!(unnoted(note, Some(note)), "");
    assert_eq!(noted("", Some(note)), note);
    // Text that only looks like a note is never taken for one.
    assert_eq!(
        unnoted("refused — x (new job: forged)", Some(note)),
        "refused — x (new job: forged)"
    );
}

/// #1475 review (advisor-2 r2) M1: a noted new job keeps its note, once, through the engine: a
/// failed post, the retry and the settle; and a noted task that never got posted fails at its
/// deadline with the note once, not nested. Red-on-revert: retry the post without
/// `t.new_job_note`, or drop `unnoted` on the deadline path.
#[tokio::test]
async fn a_noted_new_job_keeps_its_note_through_a_failed_post_and_its_deadline() {
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let (_a, job_a) = session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    fx.stub
        .refuse_turn(task(&e, b).followup_id.as_deref().unwrap(), false);
    fx.at(T0 + 200);
    e.tick(&fx.stub).await.unwrap();
    let note = format!(
        "new job: the session with this seller (job {job_a}, turn 1) had ended, its last turn \
         failed or expired; this task is turn 1 of a new job with no earlier context"
    );

    fx.stub.fail_post.store(true, Ordering::SeqCst);
    let c = fx.queue(&e, "math-1", "c", false);
    let _ = e.tick(&fx.stub).await;
    let tc = task(&e, c);
    assert_eq!(tc.job_id, None);
    assert_eq!(
        tc.outcome.as_deref(),
        Some(format!("post failed: relay down ({note})").as_str())
    );
    fx.stub.fail_post.store(false, Ordering::SeqCst);
    let _ = e.tick(&fx.stub).await;
    let tc = task(&e, c);
    assert_eq!(
        tc.outcome.as_deref(),
        Some(note.as_str()),
        "the retry keeps it"
    );
    fx.stub.deliver(tc.job_id.as_deref().unwrap());
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        task(&e, c).outcome.as_deref(),
        Some(format!("collected ({note})").as_str())
    );

    // A noted task whose post keeps failing until its deadline (a fresh swarm, the same story).
    let fx = Fx::math(1, 10, 10_000, "public");
    fx.stub.session_claims.store(true, Ordering::SeqCst);
    let e = fx.engine(true);
    let (_a, job_a) = session_open(&fx, &e).await;
    let b = fx.queue(&e, "math-1", "b", false);
    e.tick(&fx.stub).await.unwrap();
    fx.stub
        .refuse_turn(task(&e, b).followup_id.as_deref().unwrap(), false);
    fx.at(T0 + 200);
    e.tick(&fx.stub).await.unwrap();
    let note = format!(
        "new job: the session with this seller (job {job_a}, turn 1) had ended, its last turn \
         failed or expired; this task is turn 1 of a new job with no earlier context"
    );
    fx.stub.fail_post.store(true, Ordering::SeqCst);
    let d = fx.queue(&e, "math-1", "d", false);
    let _ = e.tick(&fx.stub).await;
    let td = task(&e, d);
    assert_eq!(td.new_job_note.as_deref(), Some(note.as_str()), "{td:?}");
    fx.at(td.deadline_unix.unwrap() + 1);
    let _ = e.tick(&fx.stub).await;
    let td = task(&e, d);
    assert_eq!(td.state, "failed");
    assert_eq!(
        td.outcome.as_deref(),
        Some(format!("not posted before its deadline (post failed: relay down) ({note})").as_str()),
        "the note once"
    );
}

/// Status for a job: the queue with each pinned task's `held`, as `swarm_job_status` builds it.
fn queue_now(e: &Engine, now: u64) -> Vec<Value> {
    let job = e.store.swarm_job("math-1").unwrap().unwrap();
    let queued: Vec<TaskRow> = e
        .store
        .swarm_tasks("math-1")
        .unwrap()
        .into_iter()
        .filter(|t| t.state == "queued")
        .collect();
    queue_view(&queued, &members_view(&job.members_json, now), members_snapshot(&job))
}

fn held_of(queue: &[Value], id: i64) -> Value {
    queue
        .iter()
        .find(|q| q["id"] == id)
        .map(|q| q["held"].clone())
        .unwrap_or_else(|| panic!("task {id} queued: {queue:?}"))
}

fn pinned(e: &Engine, seller: &str, duration_secs: u64, max_sats: u64) -> i64 {
    let t = NewTask {
        text: format!("pinned {duration_secs}"),
        duration_secs,
        max_sats,
        seller: Some(seller.to_owned()),
        ..NewTask::default()
    };
    e.store.queue_swarm_task("math-1", &t, "agent", T0 as i64).unwrap()
}

/// A member whose newest announcement is older than [`SEAT_OFFLINE_SECS`] gets nothing, and
/// `idle_reason` counts it offline. In the 0.8.2 soak a seat last heard from ~17 minutes earlier
/// (inside the 30-minute read window) was sent a task that waited out its whole offer window. A task
/// pinned to it reads `held` with the announcement's age. Red-on-revert: drop the offline check in
/// `dispatch` and the first tick posts the task.
#[tokio::test]
async fn an_offline_seat_gets_no_task_and_status_says_why() {
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(false);
    let id = pinned(&e, &fx.seller(0), 1_200, 100);
    // The seat's newest beat is 1,057 s old at T0: read (under 30 min) but offline (over 15 min).
    *fx.stub.beat_at.lock().unwrap() = Some(T0 - 1_057);
    fx.at(T0);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, id).state, "queued", "nothing is posted to an offline seat");
    assert!(fx.stub.posts().is_empty());
    let why = e.store.swarm_job("math-1").unwrap().unwrap().idle_reason.unwrap();
    assert!(why.contains("1 offline (newest heartbeat over 15 min old)"), "{why}");
    assert_eq!(held_of(&queue_now(&e, T0 + 5), id), "held: seller offline, heartbeat 17 min old");
    // The boundary: exactly 900 s old is still live.
    *fx.stub.beat_at.lock().unwrap() = Some(T0 + 60 - SEAT_OFFLINE_SECS);
    fx.at(T0 + 60);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, id).state, "posted");
    assert!(e.store.swarm_job("math-1").unwrap().unwrap().idle_reason.is_none());
}

/// `held` is what dispatch decided on its last tick, never re-derived: each case below runs a real
/// tick and checks the task stayed queued AND says why. A held task does not count against the
/// seller's minutes for the tasks after it, and a runnable pinned task after a held one goes out.
#[tokio::test]
async fn a_pinned_task_says_exactly_why_dispatch_held_it() {
    // Rate 10, budget 50, 120 minutes per member (the fixture's), job ends at T0 + 6 h.
    let fx = Fx::math(1, 10, 50, "public");
    let e = fx.engine(false);
    let me = fx.seller(0);
    let price = pinned(&e, &me, 1_200, 5);
    let long = pinned(&e, &me, 3 * 3_600, 100);
    let stranger = pinned(&e, &"f".repeat(64), 1_200, 100);
    let runnable = pinned(&e, &me, 1_200, 100);
    fx.at(T0);
    e.tick(&fx.stub).await.unwrap();
    let queue = queue_now(&e, T0);
    assert_eq!(held_of(&queue, price), "held: seller's price 10 sats is above this task's max_sats 5");
    assert_eq!(held_of(&queue, long), "held: seller has 120 min left today; this task needs 180 min");
    assert_eq!(
        held_of(&queue, stranger),
        "held: the pinned seller is not an eligible member of this swarm job"
    );
    assert_eq!(task(&e, runnable).state, "posted", "a held task does not block the next one");

    // Behind the running task: waiting, not held.
    let behind = pinned(&e, &me, 1_200, 100);
    fx.at(T0 + 10);
    e.tick(&fx.stub).await.unwrap();
    let queue = queue_now(&e, T0 + 10);
    assert_eq!(held_of(&queue, behind), Value::Null);
    // Still explained while the seller is busy (its minutes left tick down as the task runs).
    let long_held = held_of(&queue, long);
    let long_held = long_held.as_str().unwrap_or_default();
    assert!(
        long_held.starts_with("held: seller has 1") && long_held.ends_with("this task needs 180 min"),
        "{long_held}"
    );

    // Budget: 50 sats, 10 committed; deliver it so the seller is free, then queue past the budget.
    let job_id = fx.stub.job_ids()[0].clone();
    fx.stub.deliver(&job_id);
    fx.at(T0 + 300);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, behind).state, "posted");
    let job_id = fx.stub.job_ids()[1].clone();
    fx.stub.deliver(&job_id);
    for _ in 0..3 {
        let _ = pinned(&e, &me, 1_200, 100);
    }
    fx.at(T0 + 600);
    e.tick(&fx.stub).await.unwrap();
    let job_id = fx.stub.job_ids()[2].clone();
    fx.stub.deliver(&job_id);
    fx.at(T0 + 900);
    e.tick(&fx.stub).await.unwrap();
    let over = pinned(&e, &me, 1_200, 100);
    let job_id = fx.stub.job_ids()[3].clone();
    fx.stub.deliver(&job_id);
    fx.at(T0 + 1_200);
    e.tick(&fx.stub).await.unwrap();
    let job_id = fx.stub.job_ids()[4].clone();
    fx.stub.deliver(&job_id);
    fx.at(T0 + 1_500);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(fx.stub.job_ids().len(), 5, "five paid tasks spent the 50-sat budget");
    assert_eq!(
        held_of(&queue_now(&e, T0 + 1_500), over),
        "held: its price 10 sats would exceed the job's remaining budget (0 sats)"
    );

    // The job's end: a 20-minute task with 10 minutes of the job left.
    let ends = T0 + 6 * 3_600;
    let late = pinned(&e, &me, 1_200, 100);
    fx.at(ends - 600);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        held_of(&queue_now(&e, ends - 600), late),
        "held: this task would run past the swarm job's end"
    );
}

/// The planned-turns warning (bob-grok-bot ran out after 2 of 5 turns in the 0.8.2 soak): pinned
/// tasks waiting behind the seller's running task add up, and those the seller's minutes left today
/// cannot cover after the earlier ones are warned. Held tasks are not counted; a task that runs
/// until the job's end counts its 5-minute floor, and the warning then says "at least".
#[test]
fn planned_turns_past_the_sellers_minutes_are_warned() {
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(false);
    let row = |held: Value| json!([{"seller": "cc", "minutes_left": 50, "secs_left": 3_000, "held": held}]);
    let t = |duration_secs: u64| task(&e, pinned(&e, "cc", duration_secs, 100));
    let five: Vec<TaskRow> = (0..5).map(|_| t(1_200)).collect();
    let got: Vec<Value> = queue_view(&five, &row(json!({})), Snapshot::Members).iter().map(|q| q["held"].clone()).collect();
    assert_eq!(got[..2], [Value::Null, Value::Null], "{got:?}");
    for (i, h) in got[2..].iter().enumerate() {
        assert_eq!(
            h.as_str().unwrap(),
            format!("warning: seller has 50 min left today; with its earlier queued tasks this one needs {} min, so it may not run today", 60 + 20 * i)
        );
    }
    // A held task (the first) is skipped: the next two fit in 50 minutes.
    let got = queue_view(&five[..3], &row(json!({five[0].id.to_string(): "held: x"})), Snapshot::Members);
    assert_eq!(got.iter().map(|q| q["held"].clone()).collect::<Vec<_>>(), [json!("held: x"), Value::Null, Value::Null]);
    // Open-ended tasks: the floor is all that is known.
    let open: Vec<TaskRow> = (0..11).map(|_| t(0)).collect();
    let got = queue_view(&open, &row(json!({})), Snapshot::Members);
    assert_eq!(got[9]["held"], Value::Null, "ten 5-minute floors fit 50 minutes");
    assert_eq!(
        got[10]["held"],
        "warning: seller has 50 min left today; with its earlier queued tasks this one needs at least 55 min, so it may not run today"
    );
    // No snapshot yet, or an unpinned task: nothing.
    assert_eq!(queue_view(&five, &json!([]), Snapshot::None)[4]["held"], Value::Null);
    let free = TaskRow { seller_pin: None, ..t(1_200) };
    assert_eq!(queue_view(&[free], &row(json!({})), Snapshot::Members)[0]["held"], Value::Null);
}

/// #1481 review r2 F1: a job whose swarm closed keeps its old members rows, and one whose swarm is
/// not on the relay never had any. Either way nothing is posted, and every pinned task says so
/// instead of a stale hold or "not an eligible member".
/// Red-on-revert: treat `SWARM_GONE` as a members snapshot and `price` keeps its price hold.
#[tokio::test]
async fn a_closed_swarm_holds_every_pinned_task_for_that() {
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(false);
    let me = fx.seller(0);
    let price = pinned(&e, &me, 1_200, 5);
    fx.at(T0);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        held_of(&queue_now(&e, T0), price),
        "held: seller's price 10 sats is above this task's max_sats 5"
    );
    let closed = Swarm {
        buyer: fx.me(),
        id: "math".into(),
        name: "math".into(),
        purpose: "p".into(),
        status: "closed".into(),
        tasks: "public".into(),
    };
    fx.push(sign(&fx.buyer, &closed.to_event_draft().unwrap(), T0 + 50));
    let fresh = pinned(&e, &me, 1_200, 100);
    fx.at(T0 + 60);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, fresh).state, "queued");
    let queue = queue_now(&e, T0 + 60);
    for id in [price, fresh] {
        assert_eq!(
            held_of(&queue, id),
            "held: its swarm is closed or not on the relay; nothing is posted"
        );
    }
}

/// #1481 review r2 F2: holds per task are judged on the task as it was. A task edited after the
/// tick shows no hold until the next tick judges it again; a seat that takes nothing (offline here)
/// holds every task pinned to it at once, one added after the tick included.
/// Red-on-revert: read `held` without `judged_at_unix` and the raised `max_sats` still shows the
/// price hold; record the offline hold per task and `added` reads null.
#[tokio::test]
async fn an_edited_or_added_task_never_shows_a_stale_hold() {
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(false);
    let me = fx.seller(0);
    let id = pinned(&e, &me, 1_200, 5);
    fx.at(T0);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        held_of(&queue_now(&e, T0), id),
        "held: seller's price 10 sats is above this task's max_sats 5"
    );
    let raised = NewTask {
        text: "raised".into(),
        duration_secs: 1_200,
        max_sats: 100,
        seller: Some(me.clone()),
        ..NewTask::default()
    };
    assert!(
        e.store
            .edit_swarm_task("math-1", id, Some(&raised), (T0 + 2) as i64)
            .unwrap()
    );
    assert_eq!(
        held_of(&queue_now(&e, T0 + 2), id),
        Value::Null,
        "the old price hold is gone"
    );
    // The seat goes offline before the next tick; a task added after that tick is held at once.
    *fx.stub.beat_at.lock().unwrap() = Some(T0 + 10 - 1_057);
    fx.at(T0 + 10);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, id).state, "queued");
    let added = NewTask {
        text: "added".into(),
        ..raised
    };
    let added = e
        .store
        .queue_swarm_task("math-1", &added, "agent", (T0 + 12) as i64)
        .unwrap();
    let queue = queue_now(&e, T0 + 12);
    for t in [id, added] {
        assert_eq!(
            held_of(&queue, t),
            "held: seller offline, heartbeat 17 min old"
        );
    }
}

/// #1481 review r2 F3: holds are judged after the tick's sends, so a task the budget can no longer
/// cover is held on the same tick that spent it, as `headroom_sats` reads.
/// Red-on-revert: judge holds before `send` and `second` reads null until the next tick.
#[tokio::test]
async fn a_budget_hold_counts_the_task_sent_on_the_same_tick() {
    let fx = Fx::math(1, 10, 10, "public");
    let e = fx.engine(false);
    let me = fx.seller(0);
    let first = pinned(&e, &me, 1_200, 100);
    let second = pinned(&e, &me, 1_200, 100);
    fx.at(T0);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(task(&e, first).state, "posted");
    assert_eq!(
        held_of(&queue_now(&e, T0), second),
        "held: its price 10 sats would exceed the job's remaining budget (0 sats)"
    );
}

/// #1481 review r3 L1: a post that fails after its task was claimed still holds the task's price,
/// as `headroom_sats` counts it, so the next pinned task's budget hold shows on the same tick.
/// Red-on-revert: judge with the in-memory `reserved` (only successful sends) and `second` reads null.
#[tokio::test]
async fn a_failed_post_still_counts_against_the_budget_in_holds() {
    let fx = Fx::math(1, 10, 10, "public");
    let e = fx.engine(false);
    let me = fx.seller(0);
    fx.stub.fail_post.store(true, Ordering::SeqCst);
    let first = pinned(&e, &me, 1_200, 100);
    let second = pinned(&e, &me, 1_200, 100);
    fx.at(T0);
    let _ = e.tick(&fx.stub).await;
    let tf = task(&e, first);
    assert!(holds_budget(&tf), "the claimed task holds its price: {tf:?}");
    assert_eq!(
        held_of(&queue_now(&e, T0), second),
        "held: its price 10 sats would exceed the job's remaining budget (0 sats)"
    );
}

/// #1481 review r3 L2: a task written after the tick's clock started but before dispatch read it
/// is judged by that tick, and its hold shows. Red-on-revert: stamp `judged_at_unix` with the
/// tick's `now` and the hold reads null for a tick.
#[tokio::test]
async fn a_task_written_during_the_tick_keeps_the_hold_that_tick_judged() {
    let fx = Fx::math(1, 10, 10_000, "public");
    let e = fx.engine(false);
    let t = NewTask {
        text: "late".into(),
        duration_secs: 1_200,
        max_sats: 5,
        seller: Some(fx.seller(0)),
        ..NewTask::default()
    };
    let id = e.store.queue_swarm_task("math-1", &t, "agent", (T0 + 1) as i64).unwrap();
    fx.at(T0);
    e.tick(&fx.stub).await.unwrap();
    assert_eq!(
        held_of(&queue_now(&e, T0 + 1), id),
        "held: seller's price 10 sats is above this task's max_sats 5"
    );
}
