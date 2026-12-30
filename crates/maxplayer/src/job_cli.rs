//! `maxplayer job watch` — wait until posted jobs end, then exit.
//!
//! Why it exists: `get_job` is an MCP call, so it can wait only a few seconds, and a job often takes
//! minutes. An agent then has to call it again and again. This command does that wait outside the
//! agent: run it in the background, and its exit is the signal that the jobs are done.
//!
//! Read-only. It asks the buyer daemon for the same `get_job` view the MCP tool returns, and never
//! awards, collects or pays: the daemon settles a delivery on its own, watched or not.

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use maxplayer_core::job_lifecycle::clean_seller_reason;
use serde_json::{Value, json};

const SUCCESS: i32 = 0;
const USAGE_ERROR: i32 = 1;
const RUNTIME_ERROR: i32 = 2;
/// Every job ended, and at least one of them did not settle.
const NOT_SETTLED: i32 = 3;
/// `--timeout-secs` ran out with a job still in work.
const TIMED_OUT: i32 = 4;

/// The pause between two rounds of reads. Each read is one relay read by the daemon.
const POLL_INTERVAL: Duration = Duration::from_secs(15);
/// How long one read may take. The daemon bounds its own relay read to a few seconds, so only a stuck
/// daemon reaches this; it then counts as a failed read instead of hanging the watch.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a bad state the daemon may still leave on its own must last before it is reported. The
/// daemon retries a refused settle at least every 60 s, so this covers two of its tries.
const HOLD_SECS: u64 = 130;
/// How long a job may stay unreadable before the watch gives up. Exiting wakes the caller; a watch
/// that can read nothing and stays silent would not.
const UNREADABLE_SECS: u64 = 600;

#[derive(Debug, PartialEq, Eq)]
struct Opts {
    job_ids: Vec<String>,
    timeout_secs: Option<u64>,
    json: bool,
    home: Option<PathBuf>,
}

/// How a job ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Settled,
    /// Delivered, but the settle is refused.
    Failed,
    /// Delivered, and only an explicit `collect` settles it.
    CollectRequired,
    /// The held funds were released: a seller failure or a missed deadline.
    Released,
    /// No seller was awarded and the daemon no longer tries.
    NotAwarded,
    /// Awarded without a reservation, and nothing arrived by the deadline.
    NotDelivered,
    /// The relay refused the offer.
    PublishRefused,
    /// The relay answered and holds no such offer.
    NotFound,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Settled => "settled",
            Self::Failed => "failed",
            Self::CollectRequired => "collect_required",
            Self::Released => "released",
            Self::NotAwarded => "not_awarded",
            Self::NotDelivered => "not_delivered",
            Self::PublishRefused => "publish_refused",
            Self::NotFound => "not_found",
        }
    }

    /// The text for a person when the view itself carries no reason.
    fn meaning(self) -> &'static str {
        match self {
            Self::Settled => "delivered and settled",
            Self::Failed => "delivered, but the settle was refused",
            Self::CollectRequired => {
                "delivered, but the daemon does not settle it on its own; run `maxplayer collect <job_id>`"
            }
            Self::Released => "ended without a payable delivery; nothing was paid",
            Self::NotAwarded => "no seller was awarded; nothing was paid",
            Self::NotDelivered => "the seller did not deliver in time",
            Self::PublishRefused => "the relay refused the offer; post the job again",
            Self::NotFound => "the relay has no job with this id",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// Still in work.
    Waiting,
    /// Ended.
    Ended(Outcome),
    /// Looks ended, but the daemon may still change it: report it only once it has lasted
    /// [`HOLD_SECS`].
    Held(Outcome),
}

/// Where one `get_job` view says the job stands. Pure.
fn classify(view: &Value, now: u64) -> Verdict {
    let settlement = &view["settlement"];
    let turn = settlement["turn"].as_u64().unwrap_or(1);
    let past_deadline = view["offer"]["deadline_unix"]
        .as_u64()
        .is_some_and(|at| at > 0 && now > at);
    match settlement["state"].as_str().unwrap_or_default() {
        "settled" => Verdict::Ended(Outcome::Settled),
        "collect_required" => Verdict::Ended(Outcome::CollectRequired),
        // Before a delivery, `failed` can only be a settle try that could not read the relay: the
        // seller may still be at work. A later turn says `failed` only once it was delivered.
        "failed"
            if turn >= 2
                || view["awarded_delivery_pending"] == true
                || view["accepted"].is_object() =>
        {
            Verdict::Held(Outcome::Failed)
        }
        // The daemon releases a reserved job that missed its deadline, which ends the wait. Without
        // a reservation there is nothing to release, so the deadline has to end it here.
        "awaiting_delivery" if settlement["mode"] == "manual" && past_deadline => {
            Verdict::Held(Outcome::NotDelivered)
        }
        "none" => {
            if view["publish_refused"].is_string() {
                Verdict::Ended(Outcome::PublishRefused)
            } else if turn >= 2 || view["seller_failure"].is_object() {
                Verdict::Ended(Outcome::Released)
            } else if view["reservation_state"] == "released" {
                Verdict::Held(Outcome::Released)
            } else if view["auto_award_state"] == "parked" || past_deadline {
                Verdict::Held(Outcome::NotAwarded)
            } else if view["offer"].is_null() && view["read_confirmed"] == true {
                Verdict::Held(Outcome::NotFound)
            } else {
                Verdict::Waiting
            }
        }
        _ => Verdict::Waiting,
    }
}

/// One job being watched.
struct Watched {
    job_id: String,
    /// The held outcome and when it was first seen.
    held: Option<(Outcome, u64)>,
    /// When the current run of failed reads began.
    unreadable_since: Option<u64>,
    /// The last state read, for the timeout line.
    last_state: Option<String>,
    done: bool,
}

/// The watch loop's contact with the world, so tests drive it without a daemon or a real clock.
trait World {
    fn read(&mut self, job_id: &str) -> Result<Value, String>;
    /// Seconds since the Unix epoch.
    fn now(&mut self) -> u64;
    fn sleep(&mut self, pause: Duration);
}

fn watch(world: &mut dyn World, opts: &Opts, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut jobs: Vec<Watched> = Vec::new();
    for job_id in &opts.job_ids {
        if !jobs.iter().any(|job| &job.job_id == job_id) {
            jobs.push(Watched {
                job_id: job_id.clone(),
                held: None,
                unreadable_since: None,
                last_state: None,
                done: false,
            });
        }
    }
    let timeout_at = opts
        .timeout_secs
        .map(|secs| world.now().saturating_add(secs));
    let mut code = SUCCESS;
    loop {
        for job in jobs.iter_mut().filter(|job| !job.done) {
            // A null `settlement` means the daemon could not read its ledger: nothing was learned.
            let read = world.read(&job.job_id).and_then(|view| {
                if view["settlement"].is_object() {
                    Ok(view)
                } else {
                    Err("the buyer daemon could not read its reservation ledger".to_owned())
                }
            });
            let now = world.now();
            let view = match read {
                Ok(view) => view,
                Err(error) => {
                    let since = *job.unreadable_since.get_or_insert_with(|| {
                        let _ = writeln!(
                            err,
                            "{}: could not read the job, will try again: {error}",
                            job.job_id
                        );
                        now
                    });
                    if now.saturating_sub(since) >= UNREADABLE_SECS {
                        let _ = writeln!(
                            err,
                            "{}: could not read the job for {UNREADABLE_SECS}s, so its state is unknown; this does \
                             not mean it failed: {error}",
                            job.job_id
                        );
                        return RUNTIME_ERROR;
                    }
                    continue;
                }
            };
            job.unreadable_since = None;
            job.last_state = view["settlement"]["state"].as_str().map(str::to_owned);
            let outcome = match classify(&view, now) {
                Verdict::Waiting => {
                    job.held = None;
                    continue;
                }
                Verdict::Ended(outcome) => outcome,
                Verdict::Held(outcome) => {
                    let since = match job.held {
                        Some((held, since)) if held == outcome => since,
                        _ => now,
                    };
                    job.held = Some((outcome, since));
                    if now.saturating_sub(since) < HOLD_SECS {
                        continue;
                    }
                    outcome
                }
            };
            job.done = true;
            if outcome != Outcome::Settled {
                code = NOT_SETTLED;
            }
            let _ = writeln!(
                out,
                "{}",
                ended_line(&job.job_id, outcome, &view, opts.json)
            );
            let _ = out.flush();
        }
        if jobs.iter().all(|job| job.done) {
            return code;
        }
        let mut pause = POLL_INTERVAL;
        if let Some(at) = timeout_at {
            let left = at.saturating_sub(world.now());
            if left == 0 {
                for job in jobs.iter().filter(|job| !job.done) {
                    let state = job.last_state.as_deref().unwrap_or("unknown");
                    let line = if opts.json {
                        json!({"job_id": job.job_id, "outcome": "timeout", "state": state})
                            .to_string()
                    } else {
                        format!(
                            "{} timeout: still in work (state: {state}); the job goes on",
                            job.job_id
                        )
                    };
                    let _ = writeln!(out, "{line}");
                }
                return TIMED_OUT;
            }
            pause = pause.min(Duration::from_secs(left));
        }
        world.sleep(pause);
    }
}

/// The one line printed when a job ends.
fn ended_line(job_id: &str, outcome: Outcome, view: &Value, as_json: bool) -> String {
    let settlement = &view["settlement"];
    if as_json {
        let mut line =
            json!({"job_id": job_id, "outcome": outcome.as_str(), "settlement": settlement});
        for key in ["seller_failure", "publish_refused"] {
            if !view[key].is_null() {
                line[key] = view[key].clone();
            }
        }
        return line.to_string();
    }
    let mut line = format!(
        "{job_id} {}: {}",
        outcome.as_str(),
        outcome.meaning().replace("<job_id>", job_id)
    );
    let turn = settlement["turn"].as_u64().unwrap_or(1);
    if turn >= 2 {
        line.push_str(&format!(" (turn {turn})"));
    }
    if outcome == Outcome::Settled {
        if let Some(path) = settlement["results_path"].as_str() {
            line.push_str(&format!("; files in {path}"));
        } else if settlement["delivery"] == "store" {
            line.push_str(&format!(
                "; read it with `maxplayer delivery show {job_id}`"
            ));
        }
        return line;
    }
    // Text from the seller or the relay: cleaned, so it cannot break the line or hide characters.
    // A later turn has its reason only in the note.
    let turn_note = if turn >= 2 {
        &settlement["note"]
    } else {
        &Value::Null
    };
    let reason = [
        &settlement["error"],
        &view["seller_failure"]["reason"],
        &view["publish_refused"],
        turn_note,
    ]
    .into_iter()
    .find_map(|text| text.as_str().and_then(clean_seller_reason));
    if let Some(reason) = reason {
        line.push_str(&format!(" ({reason})"));
    }
    line
}

fn parse_watch(args: &[String]) -> Result<Opts, String> {
    let mut opts = Opts {
        job_ids: Vec::new(),
        timeout_secs: None,
        json: false,
        home: None,
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => opts.json = true,
            "--timeout-secs" => {
                let value = args.next().ok_or("--timeout-secs requires a value")?;
                let secs = value.parse::<u64>().ok().filter(|&secs| secs > 0);
                opts.timeout_secs = Some(secs.ok_or_else(|| {
                    format!("--timeout-secs must be a whole number above 0, not {value}")
                })?);
            }
            "--home" => {
                opts.home = Some(PathBuf::from(args.next().ok_or("--home requires a value")?))
            }
            flag if flag.starts_with('-') => return Err(format!("unknown flag {flag}")),
            id if id.starts_with("preparation:") => {
                return Err(format!(
                    "{id} is a preparation handle, not a job id; poll it with get_job until it returns the job_id"
                ));
            }
            id if id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) => {
                opts.job_ids.push(id.to_owned());
            }
            other => {
                return Err(format!(
                    "not a job id (64 lowercase hex characters): {other}"
                ));
            }
        }
    }
    if opts.job_ids.is_empty() {
        return Err("job watch requires at least one <job_id>".to_owned());
    }
    Ok(opts)
}

fn usage(to: &mut dyn Write) {
    let _ = writeln!(
        to,
        "Usage:\n\
         \x20 maxplayer job watch <job_id>... [--timeout-secs <n>] [--json] [--home <path>]\n\
         \n\
         Waits until every job has ended, prints one line per job when it ends, then exits. Run it in\n\
         the background: its exit tells your agent that the jobs are done, so nothing has to poll.\n\
         It only reads. The buyer daemon settles and pays a delivery on its own, watched or not.\n\
         A refused settle is reported after about {HOLD_SECS}s, because the daemon tries it again first.\n\
         \n\
         \x20 --timeout-secs <n>  stop waiting after n seconds (default: no limit); the jobs go on\n\
         \x20 --json              print one JSON object per job: job_id, outcome, settlement\n\
         \n\
         Outcomes: settled, failed, collect_required, released, not_awarded, not_delivered,\n\
         publish_refused, not_found (and timeout, with --timeout-secs)\n\
         Exit codes: 0 every job settled, 1 usage error, 2 a job could not be read,\n\
         3 every job ended but at least one did not settle, 4 the timeout ran out"
    );
}

struct Daemon {
    home: maxplayer_core::home::MaxplayerHome,
}

impl World for Daemon {
    fn read(&mut self, job_id: &str) -> Result<Value, String> {
        // Connect-or-spawn on every read: a daemon that was upgraded or restarted meanwhile is found.
        crate::daemon::ensure_then_call_within(
            &self.home,
            "get_job",
            json!({ "job_id": job_id }),
            READ_TIMEOUT,
        )
    }

    fn now(&mut self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs())
    }

    fn sleep(&mut self, pause: Duration) {
        std::thread::sleep(pause);
    }
}

/// Entry from `cli::run` for `maxplayer job ...`.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    use maxplayer_core::home;

    if crate::cli::is_help_request(args) {
        usage(out);
        return SUCCESS;
    }
    let parsed = match args.split_first() {
        Some((verb, rest)) if verb == "watch" => parse_watch(rest),
        Some((verb, _)) => Err(format!("unknown job command {verb}")),
        None => Err("job requires a command".to_owned()),
    };
    let opts = match parsed {
        Ok(opts) => opts,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            usage(err);
            return USAGE_ERROR;
        }
    };
    let root = match opts.home.clone().map_or_else(home::default_home_dir, Ok) {
        Ok(root) => root,
        Err(error) => {
            let _ = writeln!(err, "{error}");
            return RUNTIME_ERROR;
        }
    };
    match home::bootstrap(&root) {
        Ok(home) => watch(&mut Daemon { home }, &opts, out, err),
        Err(error) => {
            let _ = writeln!(err, "{error}");
            RUNTIME_ERROR
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const DEADLINE: u64 = 10_000;

    fn id(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn view(state: &str) -> Value {
        json!({
            "offer": {"deadline_unix": DEADLINE},
            "read_confirmed": true,
            "reservation_state": "reserved",
            "auto_award_state": "awarded",
            "settlement": {"mode": "auto", "state": state, "turn": 1, "note": "n"},
        })
    }

    fn with(mut view: Value, key: &str, value: Value) -> Value {
        view[key] = value;
        view
    }

    /// Plays each job's reads in order and repeats the last one; the clock moves only on `sleep`.
    struct Script {
        now: u64,
        reads: HashMap<String, Vec<Result<Value, String>>>,
        calls: usize,
    }

    impl Script {
        fn new(jobs: Vec<(String, Vec<Result<Value, String>>)>) -> Self {
            Self {
                now: 1_000,
                reads: jobs.into_iter().collect(),
                calls: 0,
            }
        }
    }

    impl World for Script {
        fn read(&mut self, job_id: &str) -> Result<Value, String> {
            self.calls += 1;
            assert!(self.calls < 5_000, "the watch never ends");
            let reads = self.reads.get_mut(job_id).unwrap();
            if reads.len() > 1 {
                reads.remove(0)
            } else {
                reads[0].clone()
            }
        }
        fn now(&mut self) -> u64 {
            self.now
        }
        fn sleep(&mut self, pause: Duration) {
            assert!(!pause.is_zero(), "a zero pause would spin");
            self.now += pause.as_secs();
        }
    }

    fn drive(world: &mut Script, args: &[&str]) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = watch(world, &parse_watch(&args).unwrap(), &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn job_watch_waits_through_the_work_and_exits_zero_when_every_job_settles() {
        let (a, b) = (id('a'), id('b'));
        let mut world = Script::new(vec![
            (
                a.clone(),
                vec![
                    Ok(view("awaiting_delivery")),
                    Ok(view("settling")),
                    Ok(view("settled")),
                ],
            ),
            (b.clone(), vec![Ok(view("settled"))]),
        ]);
        let (code, out, err) = drive(&mut world, &[&a, &b, &a]);
        assert_eq!((code, err.as_str()), (SUCCESS, ""));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "one line per job, a repeated id counts once: {out}"
        );
        assert!(
            lines[0].starts_with(&format!("{b} settled:")),
            "printed as each one ends: {out}"
        );
        assert!(lines[1].starts_with(&format!("{a} settled:")), "{out}");
        assert_eq!(world.calls, 4, "a job that ended is not read again");
    }

    #[test]
    fn job_watch_reports_a_failed_settle_only_when_it_lasts() {
        let a = id('a');
        let mut failed = with(view("failed"), "awarded_delivery_pending", json!(true));
        failed["settlement"]["error"] = json!("no funds at\na mint the seller accepts");
        let mut world = Script::new(vec![(
            a.clone(),
            vec![Ok(failed.clone()), Ok(failed.clone()), Ok(view("settled"))],
        )]);
        assert_eq!(
            drive(&mut world, &[&a]).0,
            SUCCESS,
            "the daemon's own retry settled it"
        );

        let mut world = Script::new(vec![(a.clone(), vec![Ok(failed)])]);
        let (code, out, _) = drive(&mut world, &[&a]);
        assert_eq!(code, NOT_SETTLED);
        assert!(
            world.now - 1_000 >= HOLD_SECS,
            "reported too early, after {}s",
            world.now - 1_000
        );
        assert_eq!(
            out.lines().count(),
            1,
            "seller text cannot add a line: {out}"
        );
        assert!(
            out.contains("no funds at a mint the seller accepts"),
            "{out}"
        );
    }

    #[test]
    fn job_watch_restarts_the_hold_when_the_job_recovers_in_between() {
        let a = id('a');
        let failed = with(view("failed"), "accepted", json!({"job_id": "x"}));
        let mut reads: Vec<Result<Value, String>> = vec![Ok(failed.clone()); 8];
        reads.push(Ok(view("settling")));
        reads.extend(vec![Ok(failed); 8]);
        reads.push(Ok(view("settled")));
        let mut world = Script::new(vec![(a.clone(), reads)]);
        assert_eq!(drive(&mut world, &[&a]).0, SUCCESS);
    }

    #[test]
    fn job_watch_survives_failed_reads_and_gives_up_when_nothing_can_be_read() {
        let a = id('a');
        let gone = || Err("relay down".to_owned());
        let no_ledger = with(view("none"), "settlement", Value::Null);
        let mut world = Script::new(vec![(
            a.clone(),
            vec![gone(), Ok(no_ledger), gone(), Ok(view("settled"))],
        )]);
        let (code, _, err) = drive(&mut world, &[&a]);
        assert_eq!(code, SUCCESS);
        assert_eq!(
            err.lines().count(),
            1,
            "one line per run of failed reads: {err}"
        );

        let mut world = Script::new(vec![(a.clone(), vec![gone()])]);
        let (code, out, err) = drive(&mut world, &[&a]);
        assert_eq!((code, out.as_str()), (RUNTIME_ERROR, ""));
        assert!(world.now - 1_000 >= UNREADABLE_SECS);
        assert!(err.contains("does not mean it failed"), "{err}");
    }

    #[test]
    fn job_watch_timeout_names_the_jobs_still_in_work() {
        let (a, b) = (id('a'), id('b'));
        let mut world = Script::new(vec![
            (a.clone(), vec![Ok(view("settled"))]),
            (b.clone(), vec![Ok(view("awaiting_delivery"))]),
        ]);
        let (code, out, _) = drive(&mut world, &[&a, &b, "--timeout-secs", "20", "--json"]);
        assert_eq!(
            (code, world.now),
            (TIMED_OUT, 1_020),
            "the last pause is cut to the time left"
        );
        let lines: Vec<Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["outcome"], "settled");
        assert_eq!(lines[0]["settlement"]["state"], "settled");
        assert_eq!(
            lines[1],
            json!({"job_id": b, "outcome": "timeout", "state": "awaiting_delivery"})
        );
    }

    #[test]
    fn job_watch_knows_every_way_a_job_ends() {
        let none = || with(view("none"), "reservation_state", json!("none"));
        let open = || with(none(), "auto_award_state", json!("pending"));
        let released = || with(view("none"), "reservation_state", json!("released"));
        let mut manual = view("awaiting_delivery");
        manual["settlement"]["mode"] = json!("manual");
        let mut turn_two = view("none");
        turn_two["settlement"]["turn"] = json!(2);
        let mut failed_turn_two = view("failed");
        failed_turn_two["settlement"]["turn"] = json!(2);
        let late = DEADLINE + 1;
        let cases = [
            ("open offer", open(), 1_000, Verdict::Waiting),
            (
                "open offer at its deadline",
                open(),
                DEADLINE,
                Verdict::Waiting,
            ),
            (
                "no award by the deadline",
                open(),
                DEADLINE + 1,
                Verdict::Held(Outcome::NotAwarded),
            ),
            (
                "award parked",
                with(none(), "auto_award_state", json!("parked")),
                1_000,
                Verdict::Held(Outcome::NotAwarded),
            ),
            (
                "released",
                released(),
                1_000,
                Verdict::Held(Outcome::Released),
            ),
            (
                "seller failure",
                with(released(), "seller_failure", json!({"reason": "r"})),
                1_000,
                Verdict::Ended(Outcome::Released),
            ),
            (
                "turn refused",
                turn_two,
                1_000,
                Verdict::Ended(Outcome::Released),
            ),
            (
                "offer refused",
                with(
                    with(open(), "offer", Value::Null),
                    "publish_refused",
                    json!("invalid"),
                ),
                1_000,
                Verdict::Ended(Outcome::PublishRefused),
            ),
            (
                "unknown id",
                with(open(), "offer", Value::Null),
                1_000,
                Verdict::Held(Outcome::NotFound),
            ),
            (
                "offer read not answered",
                with(
                    with(open(), "offer", Value::Null),
                    "read_confirmed",
                    json!(false),
                ),
                1_000,
                Verdict::Waiting,
            ),
            (
                "collect required",
                view("collect_required"),
                1_000,
                Verdict::Ended(Outcome::CollectRequired),
            ),
            (
                "failed before a delivery",
                view("failed"),
                1_000,
                Verdict::Waiting,
            ),
            (
                "failed on a delivery",
                with(view("failed"), "awarded_delivery_pending", json!(true)),
                1_000,
                Verdict::Held(Outcome::Failed),
            ),
            (
                "failed on turn two",
                failed_turn_two,
                1_000,
                Verdict::Held(Outcome::Failed),
            ),
            // The daemon releases a reserved job itself, so the watch waits for that.
            (
                "reserved, late",
                view("awaiting_delivery"),
                late,
                Verdict::Waiting,
            ),
            (
                "no reservation, in time",
                manual.clone(),
                late - 1,
                Verdict::Waiting,
            ),
            (
                "no reservation, late",
                manual,
                late,
                Verdict::Held(Outcome::NotDelivered),
            ),
            ("settling", view("settling"), late, Verdict::Waiting),
            (
                "a state from a newer daemon",
                view("new_state"),
                1_000,
                Verdict::Waiting,
            ),
        ];
        for (name, view, now, expected) in cases {
            assert_eq!(classify(&view, now), expected, "{name}");
        }
    }

    #[test]
    fn job_watch_refuses_bad_arguments() {
        let good = id('a');
        for (args, expected) in [
            (vec![], "at least one"),
            (vec!["abc"], "not a job id"),
            (vec!["preparation:x"], "preparation handle"),
            (vec![good.as_str(), "--timeout-secs"], "requires a value"),
            (vec![good.as_str(), "--timeout-secs", "0"], "above 0"),
            (vec![good.as_str(), "--wat"], "unknown flag"),
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
            let error = parse_watch(&args).unwrap_err();
            assert!(error.contains(expected), "{args:?}: {error}");
        }
    }
}
