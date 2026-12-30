//! `list_jobs`: every job of this home that is still in work, from local state only.
//!
//! Why it exists: the daemon knows its jobs, but nothing listed them. An agent session that did not
//! post a job (or lost its context) could not find out that the job exists, and could post it again.
//!
//! Read-only and offline: the reservation ledger, the award and turn rows, and the locally stored
//! offer. It never reads the relay, so a delivery the daemon has not acted on yet still shows as
//! `awaiting_delivery`; `get_job` has the full, current view of one job. The task text comes from the
//! private content store and is only returned, never copied: `buyer.sqlite` must not hold it.
use super::*;
use crate::private_content::{channel::ContentContext, public_v2};

/// The state of a job without a confirmed award (`get_job.settlement.state` is `none` there).
const AWAITING_AWARD: &str = "awaiting_award";
/// The error of a later turn that is open while this home has sessions switched off.
const SESSIONS_OFF: &str = "this turn is open, but sessions are off on this home ([sessions] \
     enabled = false in config.toml), so the daemon does not settle it";
/// How much of the task's first line is returned: enough to recognise the job.
const TASK_CHARS: usize = 120;

pub(super) async fn list_jobs(context: &Arc<BuyerContext>, id: Value) -> Response {
    let context = Arc::clone(context);
    // Several database reads per job, and each can wait for a lock: not on the async runtime.
    let jobs = tokio::task::spawn_blocking(move || in_work(&context))
        .await
        .unwrap_or_else(|_| Err("reading the job records stopped".into()));
    match jobs {
        Ok(jobs) => Response::ok(id, json!({ "count": jobs.len(), "jobs": jobs })),
        // A list that silently leaves a job out would say "no such job" about money in flight.
        Err(error) => Response::err(id, CODE_INTERNAL, format!("list_jobs: {error}")),
    }
}

fn in_work(context: &BuyerContext) -> Result<Vec<Value>, String> {
    let rows = context
        .store
        .jobs_in_work()
        .map_err(|error| error.to_string())?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let offers = Offers::open(context);
    rows.into_iter()
        .map(|(job_id, since)| entry(context, &offers, &job_id, since))
        .collect()
}

fn entry(
    context: &BuyerContext,
    offers: &Offers,
    job_id: &str,
    since: i64,
) -> Result<Value, String> {
    let award = context
        .store
        .award_record(job_id)
        .map_err(|error| error.to_string())?;
    let facts = settlement::facts(context, job_id, award.is_some(), false)?;
    let settlement = settlement::hint(&facts);
    let mut turn = settlement["turn"].as_u64().unwrap_or(1);
    let mut state = match settlement["state"].as_str() {
        None | Some("none") => AWAITING_AWARD,
        Some(state) => state,
    };
    let mut error = settlement.get("error").cloned();
    let turns = context
        .store
        .session_turns(job_id)
        .map_err(|error| error.to_string())?;
    // With sessions off, `facts` does not look at later turns and reads the job as settled, while a
    // turn is open and its price can be held. Nothing settles that turn, so say so.
    if state == "settled"
        && !context.home.config.sessions.enabled()
        && let Some(open) = session_reply::next_unsettled_turn(&turns)
    {
        turn = u64::from(open.turn);
        state = "failed";
        error = Some(json!(SESSIONS_OFF));
    }
    let offer = offers.get(job_id);
    // A later turn has its own price and deadline.
    let live_turn = turns
        .into_iter()
        .find(|row| u64::from(row.turn) == turn && session_reply::live(row));
    let (amount_sats, deadline_unix) = match (&live_turn, &offer) {
        (Some(row), _) => (Some(row.amount_sats), Some(row.deadline_unix)),
        (None, Some(offer)) => (Some(offer.amount), Some(offer.deadline_unix)),
        (None, None) => (award.as_ref().map(|award| award.amount_sats), None),
    };
    let mut job = json!({
        "job_id": job_id,
        "state": state,
        "turn": turn,
        "since_unix": since,
        "deadline_unix": deadline_unix,
        "amount_sats": amount_sats,
        "seller_pubkey": award.map(|award| award.seller_pubkey)
            .or_else(|| offer.as_ref().and_then(|offer| offer.seller_pubkey.clone())),
        "task": offer.as_ref().map(|offer| title(&offer.task)),
    });
    if let Some(error) = error {
        job["error"] = error;
    }
    Ok(job)
}

/// The first line of the task that has text, on one line, cut to [`TASK_CHARS`].
fn title(task: &str) -> String {
    let line = task
        .lines()
        .find_map(crate::job_lifecycle::clean_seller_reason)
        .unwrap_or_default();
    if line.chars().count() <= TASK_CHARS {
        return line;
    }
    let cut: String = line.chars().take(TASK_CHARS).collect();
    format!("{}…", cut.trim_end())
}

/// The locally stored offers, opened for reading only. A store that is not there or cannot be opened or an offer that is not in it costs the
/// title, never the job.
struct Offers {
    private: Option<ContentContext>,
    public: Option<public_v2::Context>,
}

impl Offers {
    fn open(context: &BuyerContext) -> Self {
        let private = buyer_keys(&context.home)
            .ok()
            .and_then(|keys| {
                ContentContext::open_existing(&context.home, &keys.public_key().to_hex()).ok()
            })
            .flatten();
        Self {
            private,
            public: public_v2::Context::open_existing(&context.home)
                .ok()
                .flatten(),
        }
    }

    fn get(&self, job_id: &str) -> Option<crate::gateway::ParsedOffer> {
        let private = self
            .private
            .as_ref()
            .and_then(|private| private.stored_offer(job_id, now_unix().max(0) as u64).ok())
            .flatten();
        if let Some(resolved) = private {
            return Some(resolved.offer);
        }
        let event = self.public.as_ref()?.store.event(job_id).ok()??;
        public_v2::validate_offer(&event).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(n: u64) -> String {
        format!("{n:064x}")
    }

    struct Daemon {
        context: Arc<BuyerContext>,
        _lock: HomeLock,
        _root: tempfile::TempDir,
        _relay: nostr_relay_builder::prelude::LocalRelay,
    }

    async fn daemon() -> Daemon {
        daemon_with(|_| ()).await
    }

    async fn daemon_with(setup: impl FnOnce(&mut MaxplayerHome)) -> Daemon {
        let relay = crate::test_relay::start_default().await;
        let root = tempfile::tempdir().expect("tempdir");
        let mut home = crate::home::bootstrap(root.path()).expect("bootstrap home");
        home.config.relay_url = relay.url().await.to_string();
        // The default is the hosted service: a test must never reach it.
        home.config.privacy.git_base = Some("https://127.0.0.1:9/git/".into());
        setup(&mut home);
        let (lock, context, _socket) = bootstrap(home).await.expect("buyer bootstrap");
        Daemon {
            context,
            _lock: lock,
            _root: root,
            _relay: relay,
        }
    }

    async fn list(context: &Arc<BuyerContext>) -> Vec<Value> {
        let request = Request {
            method: "list_jobs".into(),
            params: json!({}),
            id: json!(1),
        };
        let response = dispatch(context, request).await;
        let result = response
            .result
            .unwrap_or_else(|| panic!("{:?}", response.error));
        let jobs = result["jobs"].as_array().expect("jobs").clone();
        assert_eq!(result["count"], jobs.len());
        jobs
    }

    #[tokio::test]
    async fn list_jobs_follows_a_job_from_the_award_to_the_end() {
        let daemon = daemon().await;
        let store = &daemon.context.store;
        let (job, seller) = (hex(1), hex(0x5e11));
        assert!(list(&daemon.context).await.is_empty());

        store.put_pending_award(&job, 5, None, None, 100).unwrap();
        let jobs = list(&daemon.context).await;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["state"], AWAITING_AWARD);
        assert_eq!(jobs[0]["since_unix"], 100);
        assert_eq!(
            jobs[0]["task"],
            Value::Null,
            "no local offer: listed anyway"
        );

        // The award is signed and its funds are held, but it is not public yet.
        store.reserve(&job, 5, 1_000, 110).unwrap();
        store.mark_award_awarded(&job, 110).unwrap();
        assert_eq!(list(&daemon.context).await[0]["state"], AWAITING_AWARD);

        store
            .record_award(&job, &hex(2), &hex(3), &seller, 5, 111)
            .unwrap();
        let jobs = list(&daemon.context).await;
        assert_eq!(jobs[0]["state"], "awaiting_delivery");
        assert_eq!(jobs[0]["since_unix"], 100, "the post, not the award");
        assert_eq!(jobs[0]["seller_pubkey"], json!(seller));
        assert_eq!(jobs[0]["amount_sats"], 5);

        store.convert_to_spent(&job, 5, 120).unwrap();
        assert!(list(&daemon.context).await.is_empty(), "settled");
    }

    #[tokio::test]
    async fn list_jobs_leaves_out_parked_and_released_jobs() {
        let daemon = daemon().await;
        let store = &daemon.context.store;
        store
            .put_pending_award(&hex(1), 5, None, None, 100)
            .unwrap();
        store.mark_award_parked(&hex(1), "no claim", 101).unwrap();
        store.reserve(&hex(2), 5, 1_000, 100).unwrap();
        store.release(&hex(2), 101).unwrap();
        assert!(list(&daemon.context).await.is_empty());
    }

    /// A turn's money is held under its follow-up id. The list must name the job, not that id.
    #[tokio::test]
    async fn list_jobs_shows_a_later_turn_under_the_job_id() {
        let daemon = daemon().await;
        let store = &daemon.context.store;
        for (job, amount) in [(hex(0x10), 5_u64), (hex(0x20), 0)] {
            let followup = format!("f{}", &job[1..]);
            store.reserve(&job, amount, 1_000, 100).unwrap();
            store
                .record_award(&job, &hex(2), &hex(3), &hex(4), amount, 100)
                .unwrap();
            store.convert_to_spent(&job, amount, 110).unwrap();
            store
                .put_turn(&followup, &job, 2, "{}", amount, 9_000, 200)
                .unwrap();
            // As `reply` does it: a free turn reserves nothing.
            if amount > 0 {
                store.reserve(&followup, amount, 1_000, 200).unwrap();
            }
            assert_eq!(list(&daemon.context).await.len(), 1, "signed, not sent yet");
            store.set_turn_state(&followup, "sent", None, 200).unwrap();

            let jobs = list(&daemon.context).await;
            assert_eq!(jobs.len(), 1, "one entry per job: {jobs:?}");
            assert_eq!(jobs[0]["job_id"], json!(job));
            assert_eq!(jobs[0]["turn"], 2);
            assert_eq!(jobs[0]["state"], "awaiting_delivery");
            assert_eq!(jobs[0]["deadline_unix"], 9_000);
            assert_eq!(jobs[0]["amount_sats"], json!(amount));

            if amount > 0 {
                store.convert_to_spent(&followup, amount, 210).unwrap();
            }
            store
                .set_turn_state(&followup, "collected", None, 210)
                .unwrap();
            assert!(list(&daemon.context).await.is_empty());
        }
    }

    /// With sessions off, the settlement code reads the job as settled at turn 1.
    #[tokio::test]
    async fn list_jobs_never_calls_an_open_turn_settled_when_sessions_are_off() {
        let daemon = daemon_with(|home| home.config.sessions.enabled = Some(false)).await;
        let store = &daemon.context.store;
        let (job, followup) = (hex(0x10), format!("f{}", &hex(0x10)[1..]));
        store.reserve(&job, 5, 1_000, 100).unwrap();
        store
            .record_award(&job, &hex(2), &hex(3), &hex(4), 5, 100)
            .unwrap();
        store.convert_to_spent(&job, 5, 110).unwrap();
        store
            .put_turn(&followup, &job, 2, "{}", 7, 9_000, 200)
            .unwrap();
        store.reserve(&followup, 7, 1_000, 200).unwrap();
        store.set_turn_state(&followup, "sent", None, 200).unwrap();

        let jobs = list(&daemon.context).await;
        assert_eq!(jobs.len(), 1, "its price is held");
        assert_eq!(jobs[0]["state"], "failed");
        assert_eq!(jobs[0]["error"], SESSIONS_OFF);
        assert_eq!(jobs[0]["turn"], 2);
        assert_eq!(jobs[0]["amount_sats"], 7);
        assert_eq!(jobs[0]["deadline_unix"], 9_000);
    }

    /// A read must not make files: with no content store the job is listed without its title.
    #[tokio::test]
    async fn list_jobs_creates_no_content_store() {
        let daemon = daemon().await;
        let store = &daemon.context.store;
        let paths = ["private-content.sqlite", "public-v2.sqlite"]
            .map(|name| daemon.context.home.root.join(name));
        for path in &paths {
            assert!(!path.exists(), "precondition: {}", path.display());
        }
        store
            .put_pending_award(&hex(1), 5, None, None, 100)
            .unwrap();
        assert_eq!(list(&daemon.context).await.len(), 1);
        for path in &paths {
            assert!(!path.exists(), "list_jobs made {}", path.display());
        }
    }

    /// Through the real `post_job`: the title, price and deadline come from the local offer.
    #[tokio::test]
    async fn list_jobs_names_a_posted_job_by_its_task() {
        let daemon = daemon().await;
        let seller = nostr_sdk::prelude::Keys::generate().public_key().to_hex();
        let deadline = now_unix() as u64 + 3_600;
        let request = Request {
            method: "post_job".into(),
            params: json!({
                "task": "\n  Review the public parser\u{1b}[2J\nsecond line",
                "output": "text/plain", "output_category": "text",
                "amount_sats": 0, "payment": "none", "seller_pubkey": seller,
                "visibility": "public", "deadline_unix": deadline,
            }),
            id: json!(1),
        };
        let posted = dispatch(&daemon.context, request).await;
        let posted = posted
            .result
            .unwrap_or_else(|| panic!("{:?}", posted.error));
        let jobs = list(&daemon.context).await;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["job_id"], posted["job_id"]);
        assert_eq!(jobs[0]["task"], "Review the public parser [2J");
        assert_eq!(jobs[0]["seller_pubkey"], json!(seller));
        assert_eq!(jobs[0]["deadline_unix"], deadline);
        assert_eq!(jobs[0]["amount_sats"], 0);
        assert_eq!(jobs[0]["state"], AWAITING_AWARD);
    }

    /// A private task is encrypted content next to the offer: the title is read from there, and the
    /// list writes it nowhere. `buyer.sqlite` can be readable by other users of the machine.
    #[tokio::test]
    async fn list_jobs_reads_a_private_task_and_copies_it_nowhere() {
        let (evidence, _, _, policy) = crate::private_content::evidence::inline_fixture_for(true);
        let daemon = daemon_with(|home| {
            std::fs::write(&home.key_path, hex(1)).expect("fixture buyer key");
            home.config.privacy.service_pubkey = Some(policy.service.clone());
            home.config.privacy.git_base = Some(policy.host.git_prefix.clone());
            home.config.accepted_mints = policy.host.accepted_mints.clone();
        })
        .await;
        let home = &daemon.context.home;
        let job = evidence.offer.id.to_hex();
        {
            let task = crate::private_content::PreparedContent::decode(
                evidence.task_envelope.as_deref().expect("targeted task"),
            )
            .unwrap();
            let buyer = evidence.offer.pubkey.to_hex();
            let mut content = ContentContext::open(home, &buyer).unwrap();
            content.stage(&task, now_unix() as u64).unwrap();
            content
                .resolve_offer(&evidence.offer, now_unix() as u64)
                .unwrap();
        }
        let store = &daemon.context.store;
        store.put_pending_award(&job, 5, None, None, 100).unwrap();
        let jobs = list(&daemon.context).await;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["task"], "private task");
        assert_eq!(jobs[0]["deadline_unix"], 2_000_000_000_u64);
        for name in ["buyer.sqlite", "buyer.sqlite-wal"] {
            let bytes = std::fs::read(home.root.join(name)).unwrap_or_default();
            assert!(
                !bytes.windows(12).any(|window| window == b"private task"),
                "{name} holds task text"
            );
        }
    }

    #[test]
    fn a_long_title_is_cut_on_a_character_border() {
        let title = title(&"é".repeat(500));
        assert_eq!(title.chars().count(), TASK_CHARS + 1);
        assert!(title.ends_with('…'));
    }
}
