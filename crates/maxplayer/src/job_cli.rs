//! `maxplayer job post` — post the job a JSON file describes.
//! `maxplayer job show` — show where one job stands.
//! `maxplayer job list` — show the jobs that are still in work.
//! `maxplayer job watch` — wait until posted jobs end, then exit.
//! `maxplayer job seller` — show what one seller announces: price, free seats, what it can run.
//!
//! Why `watch` exists: `get_job` is an MCP call, so it can wait only a few seconds, and a job often takes
//! minutes. An agent then has to call it again and again. This command does that wait outside the
//! agent: run it in the background, and its exit is the signal that the jobs are done.
//!
//! `post` spends money: the daemon awards and pays a posted job on its own. It sends the file to the
//! same daemon call as the MCP tool `post_job`, which decides every rule. All other commands only
//! read: they never award, collect or pay, and the daemon settles a delivery watched or not.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use maxplayer_core::job_lifecycle::clean_seller_reason;
use serde_json::{Value, json};

use crate::daemon::AskError;

const SUCCESS: i32 = 0;
const USAGE_ERROR: i32 = 1;
const RUNTIME_ERROR: i32 = 2;
/// Every job ended, and at least one of them did not settle.
const NOT_SETTLED: i32 = 3;
/// `job seller`: the read worked, and the seller cannot take a job now.
const NOT_AVAILABLE: i32 = 3;
/// `job show`: the relay answered and has no such job.
const NO_SUCH_JOB: i32 = 3;
/// `job post`: the daemon got the job and gave no answer, so it may be posted.
const MAYBE_POSTED: i32 = 3;
/// `--timeout-secs` ran out with a job still in work, or a post is still being prepared.
const TIMED_OUT: i32 = 4;

/// The pause between two rounds of reads. Each read is one relay read by the daemon.
const POLL_INTERVAL: Duration = Duration::from_secs(15);
/// How long one read may take. The daemon bounds its own relay read to a few seconds, so only a stuck
/// daemon reaches this; it then counts as a failed read instead of hanging the watch.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// The pause between two questions about a post that is still being prepared. The daemon answers them
/// from its own records.
const PREPARE_INTERVAL: Duration = Duration::from_secs(2);
/// How long `job post` waits for a slow preparation (large inputs, a clone) before it gives the handle
/// back. The daemon goes on.
const PREPARE_SECS: u64 = 1_800;
/// How long a bad state the daemon may still leave on its own must last before it is reported. The
/// daemon retries a refused settle at least every 60 s, so this covers two of its tries.
const HOLD_SECS: u64 = 130;
/// How long a job may stay unreadable before the watch gives up. Exiting wakes the caller; a watch
/// that can read nothing and stays silent would not.
const UNREADABLE_SECS: u64 = 600;
/// Both limits above also need this many reads in a row: with several jobs and slow reads, two reads
/// of one job can be further apart than the limit itself.
const MIN_READS: u32 = 3;
/// How long after the deadline an award that is signed but not confirmed may stay open before it is
/// reported. The daemon keeps looking for it on the relay for days, and the caller has to hear of it.
const UNCONFIRMED_AWARD_SECS: u64 = 900;

#[derive(Debug, Default, PartialEq, Eq)]
struct Opts {
    job_ids: Vec<String>,
    /// `job post`: the arguments for the daemon.
    job: Value,
    /// `job seller`: the seller's public key in hex.
    seller: String,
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
    /// The funds are still held for an award that the daemon could not confirm on the relay.
    AwardUnconfirmed,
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
            Self::AwardUnconfirmed => "award_unconfirmed",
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
            Self::AwardUnconfirmed => {
                "the deadline passed and the daemon could not confirm the award on the relay; the funds stay held while it keeps looking"
            }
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
    let past_deadline_by = |secs: u64| {
        view["offer"]["deadline_unix"]
            .as_u64()
            .is_some_and(|at| at > 0 && now > at.saturating_add(secs))
    };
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
        "awaiting_delivery" if settlement["mode"] == "manual" && past_deadline_by(0) => {
            Verdict::Held(Outcome::NotDelivered)
        }
        "none" => {
            if view["publish_refused"].is_string() {
                Verdict::Ended(Outcome::PublishRefused)
            } else if turn >= 2 || view["seller_failure"].is_object() {
                Verdict::Ended(Outcome::Released)
            } else if view["reservation_state"] == "released" {
                Verdict::Held(Outcome::Released)
            } else if view["reservation_state"] == "reserved" {
                // An award is under way: signed, its funds held, not yet confirmed as public.
                if past_deadline_by(UNCONFIRMED_AWARD_SECS) {
                    Verdict::Held(Outcome::AwardUnconfirmed)
                } else {
                    Verdict::Waiting
                }
            } else if view["auto_award_state"] == "parked" || past_deadline_by(0) {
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

/// An unbroken run of equal reads of one job.
#[derive(Clone, Copy)]
struct Run {
    since: u64,
    reads: u32,
}

impl Run {
    /// The run with one more read at `now`; `None` starts a new one.
    fn extend(run: Option<Self>, now: u64) -> Self {
        let run = run.unwrap_or(Self {
            since: now,
            reads: 0,
        });
        Self {
            reads: run.reads.saturating_add(1),
            ..run
        }
    }

    fn lasted(self, now: u64, secs: u64) -> bool {
        self.reads >= MIN_READS && now.saturating_sub(self.since) >= secs
    }
}

/// One job being watched.
struct Watched {
    job_id: String,
    /// The held outcome and the reads that agreed on it.
    held: Option<(Outcome, Run)>,
    /// The current run of failed reads.
    unreadable: Option<Run>,
    /// The last state read, for the timeout line.
    last_state: Option<String>,
    done: bool,
}

/// The watch loop's contact with the world, so tests drive it without a daemon or a real clock.
trait World {
    /// One `get_job` view; an error when none came within `limit`.
    fn read(&mut self, job_id: &str, limit: Duration) -> Result<Value, String>;
    /// One daemon call that keeps apart a refusal and a lost answer.
    fn ask(&mut self, method: &str, params: Value, limit: Duration) -> Result<Value, AskError>;
    /// The daemon's `list_jobs` view.
    fn list(&mut self, limit: Duration) -> Result<Value, String>;
    /// The daemon's `get_seller` view.
    fn seller(&mut self, pubkey: &str, limit: Duration) -> Result<Value, String>;
    /// Seconds since the Unix epoch.
    fn now(&mut self) -> u64;
    fn sleep(&mut self, pause: Duration);
}

const LEDGER_UNREAD: &str = "the buyer daemon could not read its own ledger";

/// Whether the daemon read its own ledger for this view. A null `settlement` or an unread award
/// row means it did not: the view would show "no award" for a job that has one.
fn ledger_read(view: &Value) -> bool {
    view["settlement"].is_object() && view["award_read_confirmed"] != false
}

fn watch(world: &mut dyn World, opts: &Opts, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut jobs: Vec<Watched> = Vec::new();
    for job_id in &opts.job_ids {
        if !jobs.iter().any(|job| &job.job_id == job_id) {
            jobs.push(Watched {
                job_id: job_id.clone(),
                held: None,
                unreadable: None,
                last_state: None,
                done: false,
            });
        }
    }
    let timeout_at = opts
        .timeout_secs
        .map(|secs| world.now().saturating_add(secs));
    // The time left before the timeout; without a timeout, always more than any limit used here.
    let left = |world: &mut dyn World| {
        timeout_at.map_or(Duration::MAX, |at| {
            Duration::from_secs(at.saturating_sub(world.now()))
        })
    };
    let mut code = SUCCESS;
    loop {
        for job in jobs.iter_mut().filter(|job| !job.done) {
            let limit = READ_TIMEOUT.min(left(world));
            if limit.is_zero() {
                break;
            }
            let read = world.read(&job.job_id, limit).and_then(|view| {
                if ledger_read(&view) {
                    Ok(view)
                } else {
                    Err(LEDGER_UNREAD.to_owned())
                }
            });
            let now = world.now();
            let view = match read {
                Ok(view) => view,
                Err(error) => {
                    if job.unreadable.is_none() {
                        let _ = writeln!(
                            err,
                            "{}: could not read the job, will try again: {error}",
                            job.job_id
                        );
                    }
                    let run = Run::extend(job.unreadable, now);
                    job.unreadable = Some(run);
                    if run.lasted(now, UNREADABLE_SECS) {
                        let _ = writeln!(
                            err,
                            "{}: could not read the job for {}s, so its state is unknown; this does \
                             not mean it failed: {error}",
                            job.job_id,
                            now.saturating_sub(run.since)
                        );
                        return RUNTIME_ERROR;
                    }
                    continue;
                }
            };
            job.unreadable = None;
            job.last_state = view["settlement"]["state"].as_str().map(str::to_owned);
            let outcome = match classify(&view, now) {
                Verdict::Waiting => {
                    job.held = None;
                    continue;
                }
                Verdict::Ended(outcome) => outcome,
                Verdict::Held(outcome) => {
                    let same = job.held.filter(|(held, _)| *held == outcome);
                    let run = Run::extend(same.map(|(_, run)| run), now);
                    job.held = Some((outcome, run));
                    if !run.lasted(now, HOLD_SECS) {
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
        let pause = POLL_INTERVAL.min(left(world));
        if pause.is_zero() {
            for job in jobs.iter().filter(|job| !job.done) {
                let state = job.last_state.as_deref().unwrap_or("unknown");
                let line = if opts.json {
                    json!({"job_id": job.job_id, "outcome": "timeout", "state": state}).to_string()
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
            // Without the flag the command shows the first turn.
            let flag = if turn >= 2 {
                format!(" --turn {turn}")
            } else {
                String::new()
            };
            line.push_str(&format!(
                "; read it with `maxplayer delivery show {job_id}{flag}`"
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
    let mut opts = Opts::default();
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
                    "{id} is a preparation handle, not a job id; `maxplayer job show {id}` gives the job id once the job is posted"
                ));
            }
            id if is_job_id(id) => opts.job_ids.push(id.to_owned()),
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

fn is_job_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_post(args: &[String]) -> Result<Opts, String> {
    let mut opts = Opts::default();
    let mut file = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => opts.json = true,
            "--home" => {
                opts.home = Some(PathBuf::from(args.next().ok_or("--home requires a value")?))
            }
            flag if flag.starts_with('-') => return Err(format!("unknown flag {flag}")),
            _ if file.is_some() => return Err("job post takes one file".to_owned()),
            path => file = Some(Path::new(path)),
        }
    }
    opts.job = read_job(file.ok_or("job post requires a <job.json>")?)?;
    Ok(opts)
}

/// The job file as `post_job` arguments. The daemon checks the values; here only what it cannot see:
/// a field name it would silently ignore (a mistyped `max_sats` would lift the price limit), and
/// a relative path, which it would look up in the folder that it happens to run in.
fn read_job(file: &Path) -> Result<Value, String> {
    let name = file.display();
    let text = std::fs::read_to_string(file).map_err(|error| format!("{name}: {error}"))?;
    let mut job: Value =
        serde_json::from_str(&text).map_err(|error| format!("{name} is not JSON: {error}"))?;
    let fields = job
        .as_object()
        .ok_or_else(|| format!("{name} must hold one JSON object, the job"))?;
    if let Some(field) = fields
        .keys()
        .find(|field| !crate::mcp::is_post_job_field(field))
    {
        return Err(format!("{name}: a job has no field {field:?}"));
    }
    let file = std::path::absolute(file).map_err(|error| format!("{name}: {error}"))?;
    let folder = file.parent().unwrap_or(&file);
    let anchor = |path: &mut Value| -> Result<(), String> {
        if let Some(relative) = path.as_str().filter(|path| !path.is_empty()) {
            let full = folder.join(relative).into_os_string().into_string();
            *path = json!(full.map_err(|_| format!("{name}: its folder name is not UTF-8"))?);
        }
        Ok(())
    };
    if let Some(path) = job.get_mut("base_local_path") {
        anchor(path)?;
    }
    for input in job
        .get_mut("inputs")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if let Some(path) = input.get_mut("source") {
            anchor(path)?;
        }
    }
    Ok(job)
}

fn post(world: &mut dyn World, opts: &Opts, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let started = world.now();
    let mut handle: Option<String> = None;
    let mut answer = world.ask("prepare_post_job", opts.job.clone(), READ_TIMEOUT);
    loop {
        match (answer, &handle) {
            (Ok(view), _) if view["job_id"].is_string() => return posted(&view, opts, out, err),
            (Ok(view), None) if view["preparation_id"].is_string() => {
                let id = view["preparation_id"].as_str().unwrap_or_default();
                let _ = writeln!(
                    err,
                    "preparing the job; if this command is stopped, the post goes on: `maxplayer job show {id}`"
                );
                handle = Some(id.to_owned());
            }
            (Err(AskError::Refused(error)), _) => {
                let error = crate::mcp::with_prereq_hint("job post", error);
                let _ = writeln!(err, "the post failed: {error}");
                return RUNTIME_ERROR;
            }
            (Err(AskError::NotSent(error)), None) => {
                let _ = writeln!(err, "nothing was posted: {error}");
                return RUNTIME_ERROR;
            }
            // Not sent again from here: with an input file changed in between, that is a second hire.
            (answer @ (Ok(_) | Err(AskError::NoAnswer(_))), None) => {
                let error = match answer {
                    Err(AskError::NoAnswer(error)) => error,
                    _ => "its answer has no job id".to_owned(),
                };
                let _ = writeln!(
                    err,
                    "the buyer daemon got the job but gave no usable answer, so it may be posted: {error}\n\
                     Look for it with `maxplayer job list` before you post it again."
                );
                return MAYBE_POSTED;
            }
            // Still preparing, or a question about it got lost.
            (_, Some(_)) => {}
        }
        let id = handle.as_deref().unwrap_or_default();
        if world.now().saturating_sub(started) >= PREPARE_SECS {
            let _ = writeln!(
                err,
                "no job id after {}; do not post the job again, ask later: `maxplayer job show {id}`",
                span(PREPARE_SECS)
            );
            return TIMED_OUT;
        }
        world.sleep(PREPARE_INTERVAL);
        answer = world.ask("get_job", json!({ "job_id": id }), READ_TIMEOUT);
    }
}

fn refused_line(job_id: &str, reason: &str) -> String {
    format!(
        "{job_id}: the relay refused the offer, so no seller sees it: {}\n\
         To try again, give the job a new request_id.",
        clean_seller_reason(reason).unwrap_or_default()
    )
}

/// Prints the job id alone on stdout, so a script can hand it to `job watch`.
fn posted(view: &Value, opts: &Opts, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let job_id = view["job_id"].as_str().unwrap_or_default();
    if opts.json {
        let _ = writeln!(out, "{view}");
    }
    if let Some(reason) = view["publish_refused"].as_str() {
        let _ = writeln!(err, "{}", refused_line(job_id, reason));
        return RUNTIME_ERROR;
    }
    if !opts.json {
        let _ = writeln!(out, "{job_id}");
    }
    let _ = if view["deduplicated"] == true {
        writeln!(
            err,
            "this job was already posted, so nothing new was; to hire again, give it a new request_id"
        )
    } else {
        writeln!(
            err,
            "posted; the buyer daemon awards and pays it on its own. Wait for it: `maxplayer job watch {job_id}`"
        )
    };
    SUCCESS
}

fn parse_show(args: &[String]) -> Result<Opts, String> {
    let mut opts = Opts::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => opts.json = true,
            "--home" => {
                opts.home = Some(PathBuf::from(args.next().ok_or("--home requires a value")?))
            }
            flag if flag.starts_with('-') => return Err(format!("unknown flag {flag}")),
            _ if !opts.job_ids.is_empty() => return Err("job show takes one job".to_owned()),
            id if is_job_id(id) || id.starts_with("preparation:") => {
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
        return Err("job show requires a <job_id>".to_owned());
    }
    Ok(opts)
}

fn show(world: &mut dyn World, opts: &Opts, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let id = opts.job_ids[0].as_str();
    let view = match world.read(id, READ_TIMEOUT) {
        Ok(view) => view,
        Err(error) => {
            let _ = writeln!(err, "{error}");
            return RUNTIME_ERROR;
        }
    };
    if id.starts_with("preparation:") {
        return show_preparation(&view, opts, out, err);
    }
    let now = world.now();
    let text = if opts.json {
        view.to_string()
    } else {
        job_text(id, &view, now)
    };
    let _ = writeln!(out, "{text}");
    if !ledger_read(&view) {
        return RUNTIME_ERROR;
    }
    if matches!(
        classify(&view, now),
        Verdict::Held(Outcome::NotFound) | Verdict::Ended(Outcome::NotFound)
    ) {
        NO_SUCH_JOB
    } else {
        SUCCESS
    }
}

/// A post that `job post` did not wait for: still being prepared, posted, or refused by the relay.
fn show_preparation(view: &Value, opts: &Opts, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if opts.json {
        let _ = writeln!(out, "{view}");
    }
    let job_id = view["job_id"].as_str().filter(|id| is_job_id(id));
    let line = match (job_id, view["publish_refused"].as_str()) {
        (Some(job_id), Some(reason)) => {
            let _ = writeln!(err, "{}", refused_line(job_id, reason));
            return RUNTIME_ERROR;
        }
        (Some(job_id), None) => format!("posted as {job_id}"),
        (None, _) if view["status"] == "preparing" => {
            "still being prepared; there is no job id yet".to_owned()
        }
        (None, _) => {
            let _ = writeln!(
                err,
                "the buyer daemon's answer names no job, so it is not known whether this is posted"
            );
            return RUNTIME_ERROR;
        }
    };
    if !opts.json {
        let _ = writeln!(out, "{line}");
    }
    SUCCESS
}

/// One job for a person. What the view does not state is left out.
fn job_text(job_id: &str, view: &Value, now: u64) -> String {
    let text = |value: &Value| value.as_str().and_then(clean_seller_reason);
    let (offer, settlement) = (&view["offer"], &view["settlement"]);
    let mut lines = vec![format!("job: {job_id}")];
    let mut add = |label: &str, value: Option<String>| {
        if let Some(value) = value {
            lines.push(format!("{label}: {value}"));
        }
    };
    add("task", text(&offer["task"]));
    add(
        "price",
        offer["amount_sats"].as_u64().map(|sats| {
            if offer["payment_mode"] == "none" {
                "free".to_owned()
            } else {
                format!("{sats} sats")
            }
        }),
    );
    add(
        "deadline",
        offer["deadline_unix"]
            .as_u64()
            .filter(|at| *at > 0)
            .map(|at| {
                if at > now {
                    format!("{} left", span(at - now))
                } else {
                    format!("passed {} ago", span(now - at))
                }
            }),
    );
    if let Some(seller) = text(&view["awarded"]["seller_pubkey"]) {
        add("awarded to", Some(seller));
    } else if ledger_read(view) {
        add("offered to", text(&offer["seller_pubkey"]));
        add(
            "claims",
            view["claims"]
                .as_array()
                .map(|claims| claims.len().to_string()),
        );
    }
    let state = if !ledger_read(view) {
        format!("unknown: {LEDGER_UNREAD}")
    } else {
        // The same line that `watch` prints, without the job id in front.
        let ended = |outcome| {
            let line = ended_line(job_id, outcome, view, false);
            line.split_once(' ')
                .map_or_else(String::new, |(_, rest)| rest.to_owned())
        };
        match classify(view, now) {
            Verdict::Ended(outcome) => ended(outcome),
            Verdict::Held(outcome) => format!("{} (this can still change)", ended(outcome)),
            Verdict::Waiting => {
                let state = match text(&settlement["state"]).as_deref() {
                    Some("none") | None => "awaiting_award".to_owned(),
                    Some(state) => state.to_owned(),
                };
                match settlement["turn"].as_u64().filter(|turn| *turn >= 2) {
                    Some(turn) => format!("{state} (turn {turn})"),
                    None => state,
                }
            }
        }
    };
    add("state", Some(state));
    add("the seller asks", text(&view["session"]["question"]));
    lines.join("\n")
}

fn parse_list(args: &[String]) -> Result<Opts, String> {
    let mut opts = Opts::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => opts.json = true,
            "--home" => {
                opts.home = Some(PathBuf::from(args.next().ok_or("--home requires a value")?))
            }
            other => return Err(format!("job list does not take {other}")),
        }
    }
    Ok(opts)
}

fn list(world: &mut dyn World, opts: &Opts, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let listed = world.list(READ_TIMEOUT).and_then(|view| {
        view["jobs"]
            .as_array()
            .cloned()
            .ok_or_else(|| "the buyer daemon returned no job list".to_owned())
    });
    let jobs = match listed {
        Ok(jobs) => jobs,
        Err(error) => {
            let _ = writeln!(err, "could not read the jobs: {error}");
            return RUNTIME_ERROR;
        }
    };
    if jobs.is_empty() && !opts.json {
        let _ = writeln!(out, "no jobs in work");
    }
    let now = world.now();
    for job in &jobs {
        let line = if opts.json {
            job.to_string()
        } else {
            listed_line(job, now)
        };
        let _ = writeln!(out, "{line}");
    }
    SUCCESS
}

/// One job in work, on one line.
fn listed_line(job: &Value, now: u64) -> String {
    let mut line = format!(
        "{} {}",
        job["job_id"].as_str().unwrap_or("?"),
        job["state"].as_str().unwrap_or("unknown")
    );
    if let Some(turn) = job["turn"].as_u64().filter(|turn| *turn >= 2) {
        line.push_str(&format!(", turn {turn}"));
    }
    if let Some(sats) = job["amount_sats"].as_u64() {
        line.push_str(&format!(", {sats} sats"));
    }
    match job["deadline_unix"].as_u64() {
        Some(at) if at > now => line.push_str(&format!(", {} left", span(at - now))),
        Some(at) if at > 0 => {
            line.push_str(&format!(", deadline passed {} ago", span(now - at)));
        }
        _ => {
            if let Some(since) = job["since_unix"].as_u64() {
                line.push_str(&format!(", open for {}", span(now.saturating_sub(since))));
            }
        }
    }
    if let Some(task) = job["task"].as_str().and_then(clean_seller_reason) {
        line.push_str(&format!(": {task}"));
    }
    if let Some(error) = job["error"].as_str().and_then(clean_seller_reason) {
        line.push_str(&format!(" ({error})"));
    }
    line
}

fn parse_seller(args: &[String]) -> Result<Opts, String> {
    let mut opts = Opts::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => opts.json = true,
            "--home" => {
                opts.home = Some(PathBuf::from(args.next().ok_or("--home requires a value")?))
            }
            flag if flag.starts_with('-') => return Err(format!("unknown flag {flag}")),
            _ if !opts.seller.is_empty() => return Err("job seller takes one seller".to_owned()),
            // The value is not repeated: it can be a secret key pasted by mistake.
            key => {
                opts.seller = nostr_sdk::PublicKey::parse(key.trim())
                    .map_err(|_| "not a public key (64 hex characters or npub1...)")?
                    .to_hex();
            }
        }
    }
    if opts.seller.is_empty() {
        return Err("job seller requires a <npub|hex>".to_owned());
    }
    Ok(opts)
}

fn seller(world: &mut dyn World, opts: &Opts, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let view = world.seller(&opts.seller, READ_TIMEOUT).and_then(|view| {
        if view["status"].is_string() {
            Ok(view)
        } else {
            Err("the buyer daemon returned no seller status".to_owned())
        }
    });
    let view = match view {
        Ok(view) => view,
        Err(error) => {
            let _ = writeln!(err, "could not look up the seller: {error}");
            return RUNTIME_ERROR;
        }
    };
    let text = if opts.json {
        view.to_string()
    } else {
        seller_text(&view)
    };
    let _ = writeln!(out, "{text}");
    if view["status"] == "available" {
        SUCCESS
    } else {
        NOT_AVAILABLE
    }
}

/// One seller for a person. What the seller did not state is left out.
fn seller_text(view: &Value) -> String {
    // The seller wrote these: cleaned, so they cannot break the line or hide characters.
    let text = |value: &Value| value.as_str().and_then(clean_seller_reason);
    let list = |value: &Value| {
        let items: Vec<String> = value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(text)
            .collect();
        (!items.is_empty()).then(|| items.join(", "))
    };
    let said = &view["announcement"];
    let mut lines = vec![
        format!(
            "seller: {} {}",
            text(&view["name"]).unwrap_or_else(|| "(no name)".to_owned()),
            text(&view["npub"]).unwrap_or_default()
        ),
        format!(
            "status: {} - {}",
            text(&view["status"]).unwrap_or_default(),
            text(&view["note"]).unwrap_or_default()
        ),
    ];
    if let Some(rate) = said["rate_sats"].as_u64() {
        lines.push(if said["takes_free_jobs"] == true {
            "price: free (it takes no payment)".to_owned()
        } else {
            format!("price: {rate} sats or more")
        });
    }
    if let (Some(free), Some(total)) = (said["slots_free"].as_u64(), said["slots_total"].as_u64()) {
        lines.push(format!("seats: {free} of {total} free"));
    }
    let models: Vec<String> = said["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some(format!(
                "{} ({})",
                text(&entry["model"])?,
                text(&entry["family"])?
            ))
        })
        .collect();
    for (label, value) in [
        ("agents", list(&said["agents"])),
        ("models", (!models.is_empty()).then(|| models.join(", "))),
        ("can do", list(&said["capabilities"])),
        ("hardware", text(&said["hardware"])),
        ("mints", list(&said["accepted_mints"])),
        ("error", text(&said["error"])),
    ] {
        if let Some(value) = value {
            lines.push(format!("{label}: {value}"));
        }
    }
    if let Some(age) = said["age_secs"].as_u64() {
        lines.push(format!("announced: {} ago", span(age)));
    }
    lines.join("\n")
}

/// A length of time in its largest whole unit.
fn span(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m", secs / 60),
        3_600..172_800 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn usage(to: &mut dyn Write) {
    let _ = writeln!(
        to,
        "Usage:\n\
         \x20 maxplayer job post <job.json> [--json] [--home <path>]\n\
         \x20 maxplayer job show <job_id> [--json] [--home <path>]\n\
         \x20 maxplayer job list [--json] [--home <path>]\n\
         \x20 maxplayer job watch <job_id>... [--timeout-secs <n>] [--json] [--home <path>]\n\
         \x20 maxplayer job seller <npub|hex> [--json] [--home <path>]\n\
         \n\
         post: posts the job that the file describes and prints its job id. THIS SPENDS MONEY: the buyer\n\
         daemon awards and pays the job on its own, up to max_sats (default: amount_sats).\n\
         The file is one JSON object with the arguments of the MCP tool post_job. Required: task, output,\n\
         amount_sats, and seller_pubkey or \"untargeted\": true. A free job has \"amount_sats\": 0 and\n\
         \"payment\": \"none\". A relative path in it starts at the folder of the file. Example:\n\
         \x20 {{\"task\": \"...\", \"output\": \"text/plain\", \"amount_sats\": 50, \"seller_pubkey\": \"<hex>\",\n\
         \x20  \"visibility\": \"private\", \"output_category\": \"text\", \"request_id\": \"my-job-1\"}}\n\
         With a request_id, posting the same file again never hires twice. Without one, that holds only\n\
         until 10 minutes after the post.\n\
         Exit codes: 0 posted, 1 usage error or bad file, 2 the post failed (if the message names an offer,\n\
         check that offer first), 3 no answer, so it may be posted, 4 still being prepared after {}\n\
         \n\
         show: shows where one job stands now (--json: the whole view of the MCP tool get_job).\n\
         Exit codes: 0 read, 1 usage error, 2 not readable or the relay refused the offer,\n\
         3 the relay has no such job\n\
         \n\
         list: shows every job of this home that is still in work, one per line, whichever session\n\
         posted it (--json: one JSON object per job). Exit codes: 0 read, 1 usage error, 2 not readable.\n\
         \n\
         watch: waits until every job has ended, prints one line per job when it ends, then exits. Run it in\n\
         the background: its exit tells your agent that the jobs are done, so nothing has to poll.\n\
         It only reads. The buyer daemon settles and pays a delivery on its own, watched or not.\n\
         A refused settle is reported after about {HOLD_SECS}s, because the daemon tries it again first.\n\
         \n\
         \x20 --timeout-secs <n>  stop waiting after n seconds (default: no limit); the jobs go on\n\
         \x20 --json              print one JSON object per job: job_id, outcome, settlement\n\
         \n\
         Outcomes: settled, failed, collect_required, released, not_awarded, award_unconfirmed,\n\
         not_delivered, publish_refused, not_found (and timeout, with --timeout-secs)\n\
         Exit codes: 0 every job settled, 1 usage error, 2 a job could not be read,\n\
         3 every job ended but at least one did not settle, 4 the timeout ran out\n\
         \n\
         seller: shows what one seller announces: price, free seats, what it can run, and whether it can\n\
         take a job now (--json: one JSON object). It only reads. These are the seller's own claims.\n\
         Status: available, busy, named_buyers_only, no_targeted_jobs, not_accepting, not_serving,\n\
         offline, no_announcement, unreadable\n\
         Exit codes: 0 available, 1 usage error, 2 the relay could not be read, 3 any other status",
        span(PREPARE_SECS)
    );
}

struct Daemon {
    home: maxplayer_core::home::MaxplayerHome,
}

impl World for Daemon {
    fn read(&mut self, job_id: &str, limit: Duration) -> Result<Value, String> {
        // Connect-or-spawn on every read: a daemon that was upgraded or restarted meanwhile is found.
        crate::daemon::ensure_then_call_within(
            &self.home,
            "get_job",
            json!({ "job_id": job_id }),
            limit,
        )
    }

    fn ask(&mut self, method: &str, params: Value, limit: Duration) -> Result<Value, AskError> {
        crate::daemon::ensure_then_ask(&self.home, method, params, limit)
    }

    fn list(&mut self, limit: Duration) -> Result<Value, String> {
        crate::daemon::ensure_then_call_within(&self.home, "list_jobs", json!({}), limit)
    }

    fn seller(&mut self, pubkey: &str, limit: Duration) -> Result<Value, String> {
        crate::daemon::ensure_then_call_within(
            &self.home,
            "get_seller",
            json!({ "seller_pubkey": pubkey }),
            limit,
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
    type Verb = fn(&mut dyn World, &Opts, &mut dyn Write, &mut dyn Write) -> i32;
    let parsed = match args.split_first() {
        Some((verb, rest)) if verb == "post" => parse_post(rest).map(|opts| (post as Verb, opts)),
        Some((verb, rest)) if verb == "show" => parse_show(rest).map(|opts| (show as Verb, opts)),
        Some((verb, rest)) if verb == "list" => parse_list(rest).map(|opts| (list as Verb, opts)),
        Some((verb, rest)) if verb == "watch" => {
            parse_watch(rest).map(|opts| (watch as Verb, opts))
        }
        Some((verb, rest)) if verb == "seller" => {
            parse_seller(rest).map(|opts| (seller as Verb, opts))
        }
        Some((verb, _)) => Err(format!("unknown job command {verb}")),
        None => Err("job requires a command".to_owned()),
    };
    let (verb, opts) = match parsed {
        Ok(parsed) => parsed,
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
        Ok(home) => verb(&mut Daemon { home }, &opts, out, err),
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
        /// The answers to `ask`, the last one repeated, and what was asked.
        answers: Vec<Result<Value, AskError>>,
        asked: Vec<(String, Value)>,
        calls: usize,
        /// Seconds each read takes; a read that needs more than its limit fails at the limit.
        read_secs: u64,
    }

    impl Script {
        fn new(jobs: Vec<(String, Vec<Result<Value, String>>)>) -> Self {
            Self {
                now: 1_000,
                reads: jobs.into_iter().collect(),
                answers: Vec::new(),
                asked: Vec::new(),
                calls: 0,
                read_secs: 0,
            }
        }
    }

    impl World for Script {
        fn read(&mut self, job_id: &str, limit: Duration) -> Result<Value, String> {
            self.calls += 1;
            assert!(self.calls < 5_000, "the watch never ends");
            assert!(!limit.is_zero(), "a socket refuses a zero time limit");
            self.now += self.read_secs.min(limit.as_secs());
            if self.read_secs > limit.as_secs() {
                return Err("no answer in time".to_owned());
            }
            let reads = self.reads.get_mut(job_id).unwrap();
            if reads.len() > 1 {
                reads.remove(0)
            } else {
                reads[0].clone()
            }
        }
        fn ask(&mut self, method: &str, params: Value, _: Duration) -> Result<Value, AskError> {
            self.asked.push((method.to_owned(), params));
            assert!(self.asked.len() < 5_000, "the post never ends");
            if self.answers.len() > 1 {
                self.answers.remove(0)
            } else {
                self.answers[0].clone()
            }
        }
        fn list(&mut self, _: Duration) -> Result<Value, String> {
            self.reads.get_mut("list").unwrap().remove(0)
        }
        fn seller(&mut self, pubkey: &str, _: Duration) -> Result<Value, String> {
            self.reads.get_mut(pubkey).unwrap().remove(0)
        }
        fn now(&mut self) -> u64 {
            self.now
        }
        fn sleep(&mut self, pause: Duration) {
            assert!(!pause.is_zero(), "a zero pause would spin");
            self.now += pause.as_secs();
        }
    }

    /// `job post` against these daemon answers.
    fn drive_post(answers: Vec<Result<Value, AskError>>) -> (i32, String, String, Script) {
        let mut world = Script::new(Vec::new());
        world.answers = answers;
        let opts = Opts {
            job: json!({"task": "t", "amount_sats": 5}),
            ..Opts::default()
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = post(&mut world, &opts, &mut out, &mut err);
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (code, text(out), text(err), world)
    }

    fn preparing() -> Result<Value, AskError> {
        Ok(json!({"status": "preparing", "preparation_id": "preparation:1"}))
    }

    #[test]
    fn job_post_prints_the_job_id_alone() {
        let ok = json!({"status": "posted", "job_id": id('a')});
        let (code, out, _, world) = drive_post(vec![Ok(ok)]);
        assert_eq!((code, out), (SUCCESS, format!("{}\n", id('a'))));
        assert_eq!(
            world.asked,
            [(
                "prepare_post_job".to_owned(),
                json!({"task": "t", "amount_sats": 5})
            )]
        );

        let again = json!({"status": "posted", "job_id": id('a'), "deduplicated": true});
        let (code, _, err, _) = drive_post(vec![Ok(again)]);
        assert_eq!(code, SUCCESS);
        assert!(err.contains("nothing new"), "{err}");

        let refused = json!({"job_id": id('a'), "publish_refused": "bad\ntime"});
        let (code, out, err, _) = drive_post(vec![Ok(refused)]);
        assert_eq!((code, out.as_str()), (RUNTIME_ERROR, ""));
        assert!(err.contains("bad time"), "{err}");
    }

    #[test]
    fn job_post_waits_for_a_slow_preparation_and_sends_the_job_once() {
        let lost = || AskError::NoAnswer("x".to_owned());
        let ok = json!({"status": "posted", "job_id": id('b')});
        let (code, out, err, world) = drive_post(vec![
            preparing(),
            preparing(),
            Err(lost()),
            Err(AskError::NotSent("restarting".to_owned())),
            Ok(ok),
        ]);
        assert_eq!((code, out), (SUCCESS, format!("{}\n", id('b'))));
        assert!(err.contains("job show preparation:1"), "{err}");
        let methods: Vec<&str> = world.asked.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(methods[0], "prepare_post_job");
        assert!(methods[1..].iter().all(|m| *m == "get_job"), "{methods:?}");
        assert_eq!(world.asked[1].1, json!({"job_id": "preparation:1"}));

        let failed = Err(AskError::Refused("no such repo".to_owned()));
        let (code, _, err, _) = drive_post(vec![preparing(), failed]);
        assert_eq!(code, RUNTIME_ERROR);
        assert!(err.contains("the post failed: no such repo"), "{err}");

        let (code, out, err, world) = drive_post(vec![preparing()]);
        assert_eq!((code, out.as_str()), (TIMED_OUT, ""));
        assert!(err.contains("do not post the job again"), "{err}");
        assert!(world.now - 1_000 >= PREPARE_SECS);
    }

    #[test]
    fn job_post_says_when_the_job_may_be_posted() {
        for lost in [
            Err(AskError::NoAnswer("no answer in time".to_owned())),
            Ok(json!({})),
        ] {
            let (code, out, err, world) = drive_post(vec![lost]);
            assert_eq!((code, out.as_str()), (MAYBE_POSTED, ""));
            assert!(err.contains("it may be posted"), "{err}");
            assert_eq!(world.asked.len(), 1, "never sent a second time");
        }
        for (error, says) in [
            (
                AskError::NotSent("no daemon".to_owned()),
                "nothing was posted",
            ),
            (AskError::Refused("insufficient".to_owned()), "wallet setup"),
        ] {
            let (code, _, err, _) = drive_post(vec![Err(error)]);
            assert_eq!(code, RUNTIME_ERROR);
            assert!(err.contains(says), "{err}");
        }
    }

    #[test]
    fn job_post_reads_the_file_strictly_and_anchors_its_paths() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("job.json");
        let parse = |text: &str| {
            std::fs::write(&file, text).unwrap();
            parse_post(&[file.to_str().unwrap().to_owned()]).map(|opts| opts.job)
        };
        let job = parse(
            r#"{"task": "t", "base_local_path": "repo", "max_session_sats": 9,
                "inputs": [{"source": "a.txt", "path": "a.txt"}, {"source": "/b", "path": "b"}]}"#,
        )
        .unwrap();
        let here = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
        assert_eq!(
            job,
            json!({"task": "t", "base_local_path": here("repo"), "max_session_sats": 9,
                   "inputs": [{"source": here("a.txt"), "path": "a.txt"}, {"source": "/b", "path": "b"}]})
        );
        for (text, says) in [
            (r#"{"task": "t", "max_sat": 5}"#, "max_sat"),
            ("[]", "one JSON object"),
            ("{", "not JSON"),
        ] {
            let error = parse(text).unwrap_err();
            assert!(error.contains(says), "{error}");
        }
        for (args, says) in [
            (vec![], "requires a <job.json>"),
            (vec!["a", "b"], "one file"),
            (vec!["--yes"], "unknown flag"),
            (vec!["/no/such/file"], "/no/such/file"),
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
            let error = parse_post(&args).unwrap_err();
            assert!(error.contains(says), "{error}");
        }
    }

    fn drive_show(job: &str, view: Result<Value, String>, extra: &[&str]) -> (i32, String, String) {
        let mut args = vec![job.to_owned()];
        args.extend(extra.iter().map(|arg| (*arg).to_owned()));
        let mut world = Script::new(vec![(job.to_owned(), vec![view])]);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = show(&mut world, &parse_show(&args).unwrap(), &mut out, &mut err);
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (code, text(out), text(err))
    }

    #[test]
    fn job_show_prints_one_view() {
        let a = id('a');
        let mut at_work = view("awaiting_delivery");
        at_work["offer"] = json!({"task": "Fix\nstate: settled", "amount_sats": 5,
            "payment_mode": "sat", "deadline_unix": 1_090});
        at_work["awarded"] = json!({"seller_pubkey": id('c')});
        let (code, out, _) = drive_show(&a, Ok(at_work.clone()), &[]);
        assert_eq!(code, SUCCESS);
        assert_eq!(
            out,
            format!(
                "job: {a}\ntask: Fix state: settled\nprice: 5 sats\ndeadline: 1m left\n\
                 awarded to: {}\nstate: awaiting_delivery\n",
                id('c')
            )
        );
        let (_, out, _) = drive_show(&a, Ok(at_work.clone()), &["--json"]);
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), at_work);

        let (_, out, _) = drive_show(&a, Ok(view("settled")), &[]);
        assert!(
            out.contains("state: settled: delivered and settled"),
            "{out}"
        );
        let mut second = view("settled");
        second["settlement"]["turn"] = json!(2);
        second["settlement"]["delivery"] = json!("store");
        let (_, out, _) = drive_show(&a, Ok(second), &[]);
        assert!(
            out.contains(&format!("`maxplayer delivery show {a} --turn 2`")),
            "{out}"
        );

        let mut missing = with(view("none"), "offer", Value::Null);
        missing["reservation_state"] = json!("none");
        missing["auto_award_state"] = Value::Null;
        let (code, out, _) = drive_show(&a, Ok(missing), &[]);
        assert_eq!(code, NO_SUCH_JOB, "{out}");

        let (code, out, err) = drive_show(&a, Err("relay down".to_owned()), &[]);
        assert_eq!(
            (code, out.as_str(), err.as_str()),
            (RUNTIME_ERROR, "", "relay down\n")
        );
    }

    /// An unread ledger is neither "no such job" nor "not awarded".
    #[test]
    fn job_show_does_not_guess_when_the_ledger_was_not_read() {
        let a = id('a');
        let mut unread = view("none");
        unread["award_read_confirmed"] = json!(false);
        unread["read_confirmed"] = json!(true);
        unread["reservation_state"] = json!("none");
        unread["auto_award_state"] = Value::Null;
        unread["claims"] = json!([{}]);
        unread["offer"] = json!({"task": "t", "seller_pubkey": id('c')});
        let gone = with(unread.clone(), "offer", Value::Null);
        let no_settlement = with(
            with(unread.clone(), "settlement", Value::Null),
            "award_read_confirmed",
            Value::Null,
        );
        for view in [unread, gone, no_settlement] {
            let (code, out, _) = drive_show(&a, Ok(view.clone()), &[]);
            assert_eq!(code, RUNTIME_ERROR, "{out}");
            assert!(out.contains("state: unknown"), "{out}");
            assert!(
                !out.contains("offered to") && !out.contains("claims"),
                "{out}"
            );
            assert_eq!(drive_show(&a, Ok(view), &["--json"]).0, RUNTIME_ERROR);
        }
    }

    #[test]
    fn job_show_follows_a_preparation() {
        let handle = "preparation:1";
        let (code, out, _) = drive_show(handle, preparing().map_err(|_| String::new()), &[]);
        assert_eq!(code, SUCCESS);
        assert!(out.contains("still being prepared"), "{out}");
        let done = json!({"status": "posted", "job_id": id('b')});
        let (_, out, _) = drive_show(handle, Ok(done), &[]);
        assert_eq!(out, format!("posted as {}\n", id('b')));

        let refused =
            json!({"status": "posted", "job_id": id('b'), "publish_refused": "bad\ntime"});
        for args in [&[][..], &["--json"]] {
            let (code, out, err) = drive_show(handle, Ok(refused.clone()), args);
            assert_eq!(code, RUNTIME_ERROR);
            assert_eq!(out.is_empty(), args.is_empty(), "{out}");
            assert!(err.contains("the relay refused the offer") && err.contains("bad time"));
        }
        // An answer that names no job, or not a job id, is not "still being prepared".
        for odd in [json!({}), json!({"status": "posted", "job_id": "x\ny"})] {
            let (code, out, err) = drive_show(handle, Ok(odd), &[]);
            assert_eq!((code, out.as_str()), (RUNTIME_ERROR, ""));
            assert!(err.contains("not known") && !err.contains("x\ny"), "{err}");
        }
    }

    fn look_up(answer: Result<Value, String>, extra: &[&str]) -> (i32, String, String) {
        let key = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
        let mut args = vec![key.to_owned()];
        args.extend(extra.iter().map(|arg| (*arg).to_owned()));
        let mut world = Script::new(vec![(key.to_owned(), vec![answer])]);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = seller(
            &mut world,
            &parse_seller(&args).unwrap(),
            &mut out,
            &mut err,
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn seller_prints_what_is_stated_and_exits_by_status() {
        let mut view = json!({
            "npub": "npub1x", "name": "Ada\nstatus: free", "status": "available", "note": "ready",
            "announcement": {
                "age_secs": 130, "rate_sats": 21, "takes_free_jobs": false,
                "slots_total": 3, "slots_free": 2, "agents": ["claude", "codex"],
                "models": [{"family": "claude-code", "model": "opus"}], "capabilities": [],
                "hardware": null, "accepted_mints": ["https://mint.example"],
            },
        });
        let (code, out, _) = look_up(Ok(view.clone()), &[]);
        assert_eq!(code, SUCCESS);
        assert_eq!(
            out,
            "seller: Ada status: free npub1x\nstatus: available - ready\nprice: 21 sats or more\n\
             seats: 2 of 3 free\nagents: claude, codex\nmodels: opus (claude-code)\n\
             mints: https://mint.example\nannounced: 2m ago\n"
        );
        let (_, out, _) = look_up(Ok(view.clone()), &["--json"]);
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), view);

        view["announcement"]["takes_free_jobs"] = json!(true);
        view["status"] = json!("busy");
        let (code, out, _) = look_up(Ok(view), &[]);
        assert_eq!(code, NOT_AVAILABLE);
        assert!(out.contains("price: free"), "{out}");

        let none = json!({"npub": "npub1x", "name": null, "status": "no_announcement", "note": "n", "announcement": null});
        let (code, out, _) = look_up(Ok(none), &[]);
        assert_eq!(code, NOT_AVAILABLE);
        assert_eq!(
            out,
            "seller: (no name) npub1x\nstatus: no_announcement - n\n"
        );
    }

    #[test]
    fn seller_that_cannot_be_read_is_an_error_not_an_answer() {
        for answer in [Err("read incomplete".to_owned()), Ok(json!({}))] {
            let (code, out, err) = look_up(answer, &["--json"]);
            assert_eq!(code, RUNTIME_ERROR);
            assert!(
                out.is_empty() && err.contains("could not look up"),
                "{out}{err}"
            );
        }
    }

    #[test]
    fn seller_takes_one_public_key_and_never_repeats_a_wrong_one() {
        let parse = |args: &[&str]| {
            parse_seller(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
        };
        let hex = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
        let npub = "npub10xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqpkge6d";
        assert_eq!(parse(&[hex]).unwrap().seller, hex);
        assert_eq!(parse(&[npub, "--json"]).unwrap().seller, hex);
        assert_eq!(parse(&[&format!(" {npub}\n")]).unwrap().seller, hex);
        assert!(parse(&[]).is_err());
        assert!(parse(&[hex, npub]).is_err());
        assert!(parse(&[hex, "--bogus"]).is_err());
        assert!(!parse(&["nsec1secret"]).unwrap_err().contains("nsec1"));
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

    /// `job list` against one daemon answer: the exit code, stdout and stderr.
    fn drive_list(answer: Result<Value, String>, args: &[&str]) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let mut world = Script::new(vec![("list".to_owned(), vec![answer])]);
        world.now = DEADLINE;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = list(&mut world, &parse_list(&args).unwrap(), &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn job_list_prints_one_line_per_job() {
        let answer = json!({"count": 3, "jobs": [
            {"job_id": id('a'), "state": "awaiting_award", "turn": 1, "amount_sats": 0,
             "deadline_unix": DEADLINE + 90, "task": "Review the parser"},
            {"job_id": id('b'), "state": "failed", "turn": 2, "amount_sats": 50,
             "deadline_unix": DEADLINE - 7_200, "task": null, "error": "mint\nis down"},
            {"job_id": id('c'), "state": "awaiting_delivery", "turn": 1, "amount_sats": null,
             "since_unix": DEADLINE - 180, "deadline_unix": null, "task": null},
        ]});
        let (code, out, err) = drive_list(Ok(answer.clone()), &[]);
        assert_eq!(code, SUCCESS, "{err}");
        let (a, b, c) = (id('a'), id('b'), id('c'));
        assert_eq!(
            out,
            format!(
                "{a} awaiting_award, 0 sats, 1m left: Review the parser\n\
                 {b} failed, turn 2, 50 sats, deadline passed 2h ago (mint is down)\n\
                 {c} awaiting_delivery, open for 3m\n"
            )
        );
        let (code, out, _) = drive_list(Ok(answer.clone()), &["--json"]);
        assert_eq!(code, SUCCESS);
        let lines: Vec<Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(json!(lines), answer["jobs"]);
    }

    #[test]
    fn job_list_tells_an_empty_list_from_an_unreadable_one() {
        let empty = json!({"count": 0, "jobs": []});
        let (code, out, _) = drive_list(Ok(empty.clone()), &[]);
        assert_eq!((code, out.as_str()), (SUCCESS, "no jobs in work\n"));
        let (code, out, _) = drive_list(Ok(empty), &["--json"]);
        assert_eq!((code, out.as_str()), (SUCCESS, ""));
        for answer in [Err("unknown method".to_owned()), Ok(json!({}))] {
            let (code, out, err) = drive_list(answer, &[]);
            assert_eq!((code, out.as_str()), (RUNTIME_ERROR, ""));
            assert!(err.contains("could not read the jobs"), "{err}");
        }
        assert!(parse_list(&[id('a')]).is_err(), "list takes no job id");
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
    fn job_watch_slow_reads_of_many_jobs_do_not_cut_a_hold_short() {
        let ids: Vec<String> = ('a'..='f').map(id).collect();
        let args: Vec<&str> = ids.iter().map(String::as_str).collect();
        // 50 s per read: two reads of one job are 315 s apart, more than the hold.
        let failed = with(view("failed"), "awarded_delivery_pending", json!(true));
        let mut jobs: Vec<_> = ids
            .iter()
            .map(|id| (id.clone(), vec![Ok(view("settled"))]))
            .collect();
        for (_, reads) in &mut jobs[1..] {
            reads.insert(0, Ok(view("settling")));
            reads.insert(0, Ok(view("settling")));
        }
        jobs[0].1 = vec![Ok(failed.clone()), Ok(failed), Ok(view("settled"))];
        let mut world = Script::new(jobs);
        world.read_secs = 50;
        assert_eq!(drive(&mut world, &args).0, SUCCESS);
    }

    #[test]
    fn job_watch_timeout_also_bounds_the_reads() {
        let (a, b) = (id('a'), id('b'));
        let mut world = Script::new(vec![
            (a.clone(), vec![Ok(view("settled"))]),
            (b.clone(), vec![Ok(view("settled"))]),
        ]);
        world.read_secs = 1_000; // a stuck daemon
        let (code, out, _) = drive(&mut world, &[&a, &b, "--timeout-secs", "10"]);
        assert_eq!((code, world.now), (TIMED_OUT, 1_010));
        assert_eq!(out.lines().count(), 2, "both jobs are named: {out}");
    }

    #[test]
    fn job_watch_does_not_take_an_unread_award_for_no_award() {
        let a = id('a');
        let mut blind = with(view("none"), "award_read_confirmed", json!(false));
        blind["offer"]["deadline_unix"] = json!(1); // long past
        blind["reservation_state"] = json!("none");
        let mut reads = vec![Ok(blind); 15];
        reads.push(Ok(view("settled")));
        let mut world = Script::new(vec![(a.clone(), reads)]);
        assert_eq!(drive(&mut world, &[&a]).0, SUCCESS);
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
            ("award under way", view("none"), late, Verdict::Waiting),
            (
                "award under way, parked",
                with(view("none"), "auto_award_state", json!("parked")),
                1_000,
                Verdict::Waiting,
            ),
            (
                "award never confirmed",
                view("none"),
                late + UNCONFIRMED_AWARD_SECS,
                Verdict::Held(Outcome::AwardUnconfirmed),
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
