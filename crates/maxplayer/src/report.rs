//! `maxplayer report` — send a bug report or feedback to the maxplayer team (docs/specs/maxplayer-report.md).
//!
//! ```text
//! maxplayer report "<summary>" [--job <job id>] [--last-error | --error <error id>]
//!                              [--include-job-content] [--yes] [--json] [--dry-run] [--home <dir>]
//! maxplayer report --feedback "<text>" [the same options]
//! maxplayer report errors [--json] [--home <dir>]
//! maxplayer report auto [on|off] [--home <dir>]
//! ```
//!
//! The report is collected and redacted here ([`payload`], [`redact`]), shown whole, and sent only
//! after a yes (§5): a prompt on a terminal; without one, the command prints the payload, sends
//! nothing and exits 1, and the agent shows it to the user and runs the command again with `--yes`
//! once they agree. `reports.auto = "always"` skips the prompt for an error-ring report (no summary,
//! no job content); `"never"` refuses. The send is `POST /account/report`, signed (NIP-98) by this
//! home's key on its registration service, which answers the `rpt_…` id. Nothing comes back later
//! (§8).
//!
//! `report errors` lists the local error ring ([`ring`]) newest first.
//!
//! `report auto` shows or sets `[reports] send_on_error`: the seller daemon's automatic error
//! reports (§12, [`auto`]).

// The sender is started only by `seller serve` (the acp build); its tests run in every build.
#[cfg_attr(not(feature = "acp"), allow(dead_code))]
pub mod auto;
pub mod payload;
pub mod redact;
pub mod ring;

use std::io::{BufRead, Write};
use std::path::PathBuf;

const SUCCESS: i32 = 0;
const USAGE_ERROR: i32 = 1;
const RUNTIME_ERROR: i32 = 2;
/// Nothing was sent because the user has not said yes (yet): no terminal and no `--yes`, or the
/// prompt was answered no. Same number as a usage error, so a script stops either way.
const NOT_SENT: i32 = 1;

fn write_usage(out: &mut dyn Write) {
    let _ = writeln!(
        out,
        "Usage:\n\
         \x20 maxplayer report \"<what went wrong>\" [--job <job id>] [--last-error | --error <error id>]\n\
         \x20                  [--include-job-content] [--yes] [--json] [--dry-run] [--home <dir>]\n\
         \x20 maxplayer report --feedback \"<idea, request or comment>\" [--job <job id>] [the same options]\n\
         \x20 maxplayer report errors [--json] [--home <dir>]\n\
         \x20 maxplayer report auto [on|off] [--home <dir>]\n\
         \n\
         Sends a bug report, or the user's feedback, to the maxplayer team: the summary, this\n\
         maxplayer's version and OS, the home's relay and mint, `maxplayer doctor` (seller homes), the\n\
         job named by --job, and errors from this home's error ring (the one named, or the last 5).\n\
         Secrets, emails and home paths are redacted first; key files, the wallet and environment\n\
         variables are never read into it.\n\
         The whole payload is shown before anything is sent. In a terminal you are asked; without one\n\
         the payload is printed and nothing is sent: show it to the user, and run the command again\n\
         with --yes only after they agree. Never pass --yes without the user's yes.\n\
         --feedback: the text is feedback from the user, not a bug. No doctor rows go along, and an\n\
         \x20 error only with --last-error or --error. Say what they were doing and what they want.\n\
         --job: a job id (64 hex). Its prompt and delivery go along only with --include-job-content.\n\
         --last-error / --error <id>: the newest ring error, or one from `maxplayer report errors`.\n\
         \x20 With one of these the summary may be left out.\n\
         --dry-run: print the payload and send nothing.  --json: machine-readable output.\n\
         reports.auto in config.toml: ask (default) | always (an error report without a summary or\n\
         job content is sent without asking) | never (no reports, no hints).\n\
         report auto on|off: whether `maxplayer seller serve` sends a report on its own when a job\n\
         \x20 fails or the daemon hits an unexpected error (default off; without on|off, prints it).\n\
         \x20 It sends the error, job ids, state and price, doctor, and recent log lines, redacted;\n\
         \x20 never job content. reports.auto = never turns it off too.\n\
         On success prints the report id (rpt_…); quote it to the team on Discord or in a GitHub\n\
         issue to follow up. No reply comes back through maxplayer.\n\
         Exit codes: 0 sent (or dry run), 1 usage error or nothing sent yet, 2 runtime error"
    );
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Opts {
    summary: Option<String>,
    feedback: bool,
    job: Option<String>,
    last_error: bool,
    error: Option<String>,
    include_job_content: bool,
    yes: bool,
    json: bool,
    dry_run: bool,
    home: Option<PathBuf>,
}

fn is_hex64(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// Whether `value` names an error-ring entry (`err_` + 16 hex).
pub fn is_error_id(value: &str) -> bool {
    value
        .strip_prefix("err_")
        .is_some_and(|hex| hex.len() == 16 && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut opts = Opts::default();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let mut value = || {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("{arg} requires a value"))
        };
        match arg {
            "--job" => opts.job = Some(value()?),
            "--error" => opts.error = Some(value()?),
            "--home" => opts.home = Some(PathBuf::from(value()?)),
            "--feedback" => opts.feedback = true,
            "--last-error" => opts.last_error = true,
            "--include-job-content" => opts.include_job_content = true,
            "--yes" => opts.yes = true,
            "--json" => opts.json = true,
            "--dry-run" => opts.dry_run = true,
            flag if flag.starts_with("--") => return Err(format!("unknown argument {flag}")),
            text if opts.summary.is_none() => opts.summary = Some(text.to_owned()),
            _ => {
                return Err(
                    "give the summary as one quoted argument: maxplayer report \"<what went wrong>\""
                        .to_owned(),
                );
            }
        }
        index += 1;
    }
    if opts.last_error && opts.error.is_some() {
        return Err("--last-error and --error name the error twice; use one".to_owned());
    }
    if let Some(job) = &opts.job
        && !is_hex64(job)
    {
        return Err(format!("--job takes a job id (64 hex), not {job}"));
    }
    if let Some(error) = &opts.error
        && !is_error_id(error)
    {
        return Err(format!(
            "--error takes an error id like err_0123456789abcdef (`maxplayer report errors` lists \
             them), not {error}"
        ));
    }
    if opts.include_job_content && opts.job.is_none() {
        return Err("--include-job-content goes with --job".to_owned());
    }
    if opts.dry_run && opts.yes {
        return Err("--dry-run sends nothing; do not combine it with --yes".to_owned());
    }
    Ok(opts)
}

fn parse_errors_cmd(args: &[String]) -> Result<(bool, Option<PathBuf>), String> {
    let (mut json, mut home) = (false, None);
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => json = true,
            "--home" => {
                index += 1;
                home = Some(PathBuf::from(
                    args.get(index).ok_or("--home requires a value")?,
                ));
            }
            other => return Err(format!("unknown argument {other}")),
        }
        index += 1;
    }
    Ok((json, home))
}

/// `report auto [on|off] [--home <dir>]`: `Some(true|false)` sets, `None` prints.
fn parse_auto_cmd(args: &[String]) -> Result<(Option<bool>, Option<PathBuf>), String> {
    let (mut set, mut home) = (None, None);
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "on" if set.is_none() => set = Some(true),
            "off" if set.is_none() => set = Some(false),
            "--home" => {
                index += 1;
                home = Some(PathBuf::from(
                    args.get(index).ok_or("--home requires a value")?,
                ));
            }
            other => {
                return Err(format!("report auto takes on or off (once), not {other}"));
            }
        }
        index += 1;
    }
    Ok((set, home))
}

/// The one line `report auto` and `doctor` show: `on`, `off`, or why it is off.
pub fn auto_state_line(reports: &maxplayer_core::home::ReportsConfig) -> &'static str {
    if reports.sends_on_error() {
        "on"
    } else if reports.send_on_error {
        "off (reports.auto = \"never\" wins over send_on_error = true)"
    } else {
        "off"
    }
}

fn auto_cmd(
    set: Option<bool>,
    explicit_home: Option<PathBuf>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut home = match open_home(explicit_home) {
        Ok(home) => home,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            return RUNTIME_ERROR;
        }
    };
    if let Some(on) = set
        && let Err(error) = maxplayer_core::home::save_config(&mut home, |config| {
            config.reports.send_on_error = on;
        })
    {
        let _ = writeln!(err, "{error}");
        return RUNTIME_ERROR;
    }
    let _ = writeln!(
        out,
        "auto reports: {}",
        auto_state_line(&home.config.reports)
    );
    if set.is_some() {
        let _ = writeln!(
            out,
            "{}",
            if home.config.reports.sends_on_error() {
                "The seller daemon now sends a report when a job fails or it hits an unexpected \
                 error: the error, job ids, state and price, doctor and recent log lines, redacted, \
                 never job content. Restart `maxplayer seller serve` for it to take effect."
            } else {
                "The seller daemon sends no reports on its own. Restart `maxplayer seller serve` \
                 for it to take effect."
            }
        );
        if home.config.seller.is_none() {
            let _ = writeln!(
                out,
                "This home has no [seller] section yet; it applies once it serves as a seller."
            );
        }
    }
    SUCCESS
}

fn usage_error(err: &mut dyn Write, message: &str) -> i32 {
    let _ = writeln!(err, "{message}");
    write_usage(err);
    USAGE_ERROR
}

/// Entry from `cli::run` for `maxplayer report …`.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    // #570: a sole `--help` prints usage to STDOUT and exits 0 before any parse, home or network.
    if crate::cli::is_help_request(args) {
        write_usage(out);
        return SUCCESS;
    }
    if args.first().map(String::as_str) == Some("errors") {
        return match parse_errors_cmd(&args[1..]) {
            Ok((json, home)) => list_errors(json, home, out, err),
            Err(message) => usage_error(err, &message),
        };
    }
    if args.first().map(String::as_str) == Some("auto") {
        return match parse_auto_cmd(&args[1..]) {
            Ok((set, home)) => auto_cmd(set, home, out, err),
            Err(message) => usage_error(err, &message),
        };
    }
    let opts = match parse(args) {
        Ok(opts) => opts,
        Err(message) => return usage_error(err, &message),
    };
    use std::io::IsTerminal;
    let stdin = std::io::stdin();
    let interactive = stdin.is_terminal() && std::io::stdout().is_terminal();
    let home = match open_home(opts.home.clone()) {
        Ok(home) => home,
        Err(message) => return fail(&opts, out, err, "home", &message),
    };
    let sources = payload::LiveSources {
        doctor_timeout: std::time::Duration::from_secs(30),
    };
    let sink = payload::RegistrationSink {
        home: &home,
        timeout: std::time::Duration::from_secs(30),
    };
    file(
        &home,
        &opts,
        &mut stdin.lock(),
        interactive,
        &sources,
        &sink,
        out,
        err,
    )
}

/// The home a report is for: `--home`, else `MAXPLAYER_HOME` or the default. It must already hold
/// a key (a report from a brand-new key could not be linked, and the service accepts linked keys
/// only).
fn open_home(explicit: Option<PathBuf>) -> Result<maxplayer_core::home::MaxplayerHome, String> {
    let root = match explicit {
        Some(root) => root,
        None => maxplayer_core::home::default_home_dir().map_err(|e| e.to_string())?,
    };
    if !maxplayer_core::home::is_initialized(&root) {
        return Err(format!(
            "report refused: no maxplayer home with a key at {} (check --home or MAXPLAYER_HOME)",
            root.display()
        ));
    }
    maxplayer_core::home::bootstrap(&root).map_err(|e| e.to_string())
}

/// A failure: `{"error", "message"}` on stdout with `--json`, the message on stderr otherwise.
fn fail(opts: &Opts, out: &mut dyn Write, err: &mut dyn Write, code: &str, message: &str) -> i32 {
    if opts.json {
        let _ = writeln!(
            out,
            "{}",
            serde_json::json!({ "error": code, "message": message })
        );
    } else {
        let _ = writeln!(err, "{message}");
    }
    RUNTIME_ERROR
}

/// Printed (stderr) when the payload was shown but there is no terminal to ask on.
pub const NOT_SENT_NO_TERMINAL: &str = "Nothing was sent. Show the whole payload above to the \
     user. Only if they agree, run the same command again with --yes. Never add --yes without \
     their yes.";

/// The report flow after parsing: build, show, ask (or not, §5), send. `interactive`: stdin and
/// stdout are a terminal, so `input` may be read for the answer.
#[allow(clippy::too_many_arguments)]
fn file(
    home: &maxplayer_core::home::MaxplayerHome,
    opts: &Opts,
    input: &mut dyn BufRead,
    interactive: bool,
    sources: &dyn payload::Sources,
    sink: &dyn payload::Sink,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    use maxplayer_core::home::ReportsAuto;
    let auto = home.config.reports.auto;
    if auto == ReportsAuto::Never {
        return fail(
            opts,
            out,
            err,
            "reports_off",
            "maxplayer report is turned off on this home (reports.auto = \"never\" in \
             config.toml). Nothing was sent.",
        );
    }
    let request = payload::Request {
        kind: if opts.feedback {
            payload::Kind::Feedback
        } else {
            payload::Kind::Bug
        },
        summary: opts.summary.clone(),
        job_id: opts.job.clone(),
        errors: match (&opts.error, opts.last_error) {
            (Some(id), _) => payload::ErrorChoice::Id(id.clone()),
            (None, true) => payload::ErrorChoice::Last,
            (None, false) => payload::ErrorChoice::Recent,
        },
        include_job_content: opts.include_job_content,
        surface: ring::Surface::Cli,
        mcp_client: None,
    };
    let built = match payload::build(home, &request, sources) {
        Ok(built) => built,
        Err(message) => return fail(opts, out, err, "invalid_report", &message),
    };
    let shown = if opts.json {
        built.payload.to_string()
    } else {
        serde_json::to_string_pretty(&built.payload).unwrap_or_default()
    };
    if opts.dry_run {
        let _ = writeln!(out, "{shown}");
        let _ = writeln!(err, "Dry run: nothing was sent.");
        return SUCCESS;
    }
    let without_asking = request.may_send_without_asking(auto);
    if !opts.yes && !without_asking {
        if !interactive {
            if opts.json {
                let _ = writeln!(
                    out,
                    "{}",
                    serde_json::json!({ "sent": false, "payload": built.payload, "next": NOT_SENT_NO_TERMINAL })
                );
            } else {
                let _ = writeln!(out, "{shown}");
            }
            let _ = writeln!(err, "{NOT_SENT_NO_TERMINAL}");
            return NOT_SENT;
        }
        let _ = writeln!(out, "{shown}");
        let _ = write!(
            out,
            "This is everything that will be sent to the maxplayer team. Send it? [y/N] "
        );
        let _ = out.flush();
        let mut answer = String::new();
        let yes = input.read_line(&mut answer).is_ok()
            && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
        if !yes {
            let _ = writeln!(err, "Cancelled; nothing was sent.");
            return NOT_SENT;
        }
    } else if without_asking && !opts.yes && !opts.json {
        let _ = writeln!(out, "{shown}");
        let _ = writeln!(
            out,
            "reports.auto = \"always\": sending this error report without asking."
        );
    }
    match sink.send(&built.payload) {
        Ok(id) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            ring::mark_reported(&home.root, &built.errors, now);
            if opts.json {
                let _ = writeln!(out, "{}", serde_json::json!({ "id": id }));
            } else {
                let _ = writeln!(
                    out,
                    "Report sent: {id}\nNo reply comes back through maxplayer. To follow up, \
                     quote {id} to the maxplayer team on Discord or in a GitHub issue."
                );
            }
            SUCCESS
        }
        Err(error) => fail(opts, out, err, &error.code, &error.message),
    }
}

/// `maxplayer report errors`: the ring, newest first. Reads the ring file only; creates nothing.
fn list_errors(json: bool, home: Option<PathBuf>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let root = match home {
        Some(root) => root,
        None => match maxplayer_core::home::default_home_dir() {
            Ok(root) => root,
            Err(error) => {
                let _ = writeln!(err, "{error}");
                return RUNTIME_ERROR;
            }
        },
    };
    let entries = ring::newest_first(&root);
    if json {
        let list: Vec<serde_json::Value> =
            entries.iter().map(ring::ErrorEntry::to_payload).collect();
        let _ = writeln!(out, "{}", serde_json::Value::Array(list));
        return SUCCESS;
    }
    if entries.is_empty() {
        let _ = writeln!(
            out,
            "No errors recorded in {}.",
            root.join(ring::RING_FILE).display()
        );
        return SUCCESS;
    }
    for entry in &entries {
        let when = chrono::DateTime::from_timestamp(entry.at as i64, 0)
            .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
            .unwrap_or_else(|| entry.at.to_string());
        let _ = writeln!(
            out,
            "{}  {when}  {}  {}\n    {}",
            entry.id, entry.command, entry.code, entry.message
        );
    }
    let _ = writeln!(
        out,
        "Report one with: maxplayer report --error <id> \"<what went wrong>\""
    );
    SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn help_needs_no_home_or_network() {
        for list in [&["--help"][..], &["errors", "--help"]] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(run(&args(list), &mut out, &mut err), SUCCESS);
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("maxplayer report errors"), "{text}");
            assert!(
                text.contains("Never pass --yes without the user's yes"),
                "{text}"
            );
        }
    }

    #[test]
    fn refused_combinations_are_usage_errors() {
        let job = "a".repeat(64);
        for list in [
            &["x", "--last-error", "--error", "err_0123456789abcdef"][..],
            &["x", "--job", "nope"],
            &["x", "--error", "bad"],
            &["x", "--include-job-content"],
            &["x", "--dry-run", "--yes"],
            &["x", "y"],
            &["x", "--bogus"],
            &["x", "--job"],
            &["errors", "--bogus"],
            &[
                "x",
                "--job",
                job.as_str(),
                "--include-job-content",
                "--dry-run",
                "--yes",
            ],
        ] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(
                run(&args(list), &mut out, &mut err),
                USAGE_ERROR,
                "{list:?}"
            );
        }
    }

    #[test]
    fn parse_reads_every_flag() {
        let job = "a".repeat(64);
        let opts = parse(&args(&[
            "it broke",
            "--job",
            &job,
            "--error",
            "err_0123456789abcdef",
            "--include-job-content",
            "--yes",
            "--json",
            "--home",
            "/h",
        ]))
        .unwrap();
        assert_eq!(opts.summary.as_deref(), Some("it broke"));
        assert_eq!(opts.job.as_deref(), Some(job.as_str()));
        assert_eq!(opts.error.as_deref(), Some("err_0123456789abcdef"));
        assert!(opts.include_job_content && opts.yes && opts.json);
        assert_eq!(opts.home, Some(PathBuf::from("/h")));
        assert_eq!(parse(&args(&["--last-error"])).unwrap().summary, None);
    }

    /// `report auto` prints the value, `on`/`off` write `[reports] send_on_error` (and `off` leaves
    /// no key behind), `never` wins, and a bad argument is a usage error.
    #[test]
    fn report_auto_shows_and_sets_send_on_error() {
        let home = payload::tests::temp_home("cli-auto");
        let dir = home.root.to_str().unwrap().to_owned();
        let config = home.root.join("config.toml");
        let drive = |list: &[&str]| {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut full = vec!["auto"];
            full.extend_from_slice(list);
            full.extend_from_slice(&["--home", &dir]);
            let code = run(&args(&full), &mut out, &mut err);
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        };
        let (code, out, _) = drive(&[]);
        assert_eq!(
            (code, out.lines().next()),
            (SUCCESS, Some("auto reports: off"))
        );
        let (code, out, _) = drive(&["on"]);
        assert_eq!(code, SUCCESS);
        assert!(out.starts_with("auto reports: on\n"), "{out}");
        assert!(out.contains("never job content"), "{out}");
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(text.contains("send_on_error = true"), "{text}");
        let (_, out, _) = drive(&[]);
        assert_eq!(out.trim(), "auto reports: on");
        let (code, _, _) = drive(&["off"]);
        assert_eq!(code, SUCCESS);
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(!text.contains("send_on_error"), "{text}");
        for bad in [&["maybe"][..], &["on", "off"], &["--home"]] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut full = vec!["auto"];
            full.extend_from_slice(bad);
            assert_eq!(
                run(&args(&full), &mut out, &mut err),
                USAGE_ERROR,
                "{bad:?}"
            );
        }
        let mut reports = maxplayer_core::home::ReportsConfig {
            send_on_error: true,
            ..Default::default()
        };
        assert_eq!(auto_state_line(&reports), "on");
        reports.auto = maxplayer_core::home::ReportsAuto::Never;
        assert!(auto_state_line(&reports).starts_with("off (reports.auto"));
    }

    #[test]
    fn report_errors_lists_newest_first() {
        let root =
            std::env::temp_dir().join(format!("maxplayer-report-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let home = root.to_str().unwrap();
        assert_eq!(
            run(&args(&["errors", "--home", home]), &mut out, &mut err),
            SUCCESS
        );
        assert!(
            String::from_utf8(out)
                .unwrap()
                .starts_with("No errors recorded")
        );
        let redactor = redact::Redactor::default();
        let older = ring::record(&root, "get_job", "first", &redactor, 1_797_577_200).unwrap();
        let newer = ring::record(&root, "collect", "second", &redactor, 1_797_577_260).unwrap();
        let mut out = Vec::new();
        assert_eq!(
            run(
                &args(&["errors", "--home", home, "--json"]),
                &mut out,
                &mut err
            ),
            SUCCESS
        );
        let listed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(listed[0]["id"], newer.id.as_str());
        assert_eq!(listed[1]["id"], older.id.as_str());
        let mut out = Vec::new();
        assert_eq!(
            run(&args(&["errors", "--home", home]), &mut out, &mut err),
            SUCCESS
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.find(&newer.id).unwrap() < text.find(&older.id).unwrap(),
            "{text}"
        );
        assert!(
            text.contains("2026-12-18T07:01:00Z  collect  second"),
            "{text}"
        );
    }
}

/// The consent paths of `file`, with fake sources and a recording sink: nothing reaches the
/// network, and every test checks whether the sink was called.
#[cfg(test)]
mod consent_tests {
    use super::payload::tests::{FakeSources, temp_home};
    use super::payload::{SendError, Sink};
    use super::*;
    use maxplayer_core::home::{MaxplayerHome, ReportsAuto};
    use std::cell::RefCell;

    #[derive(Default)]
    pub(crate) struct RecordingSink {
        pub sent: RefCell<Vec<serde_json::Value>>,
        pub fail: Option<SendError>,
    }

    impl Sink for RecordingSink {
        fn send(&self, payload: &serde_json::Value) -> Result<String, SendError> {
            if let Some(error) = &self.fail {
                return Err(error.clone());
            }
            self.sent.borrow_mut().push(payload.clone());
            Ok("rpt_01JFAKE".to_owned())
        }
    }

    fn drive(
        home: &MaxplayerHome,
        list: &[&str],
        interactive: bool,
        stdin: &str,
        sink: &RecordingSink,
    ) -> (i32, String, String) {
        let opts = parse(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = file(
            home,
            &opts,
            &mut std::io::Cursor::new(stdin.as_bytes().to_vec()),
            interactive,
            &FakeSources::default(),
            sink,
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
    fn without_a_terminal_or_yes_the_payload_is_printed_and_nothing_is_sent() {
        let home = temp_home("cli-noterm");
        let sink = RecordingSink::default();
        let (code, out, err) = drive(&home, &["award hangs"], false, "y\n", &sink);
        assert_eq!(code, NOT_SENT);
        assert!(sink.sent.borrow().is_empty());
        let shown: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(shown["summary"], "award hangs");
        assert!(
            err.contains("run the same command again with --yes"),
            "{err}"
        );
        // --json: the payload and the instruction in one object, still nothing sent.
        let (code, out, _) = drive(&home, &["award hangs", "--json"], false, "", &sink);
        assert_eq!(code, NOT_SENT);
        let shown: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(shown["sent"], false);
        assert_eq!(shown["payload"]["summary"], "award hangs");
        assert!(sink.sent.borrow().is_empty());
    }

    /// `--feedback` goes out as feedback, and only after the same yes, whatever `reports.auto` says.
    #[test]
    fn feedback_is_sent_as_feedback_and_always_asks() {
        let mut home = temp_home("cli-feedback");
        home.config.reports.auto = ReportsAuto::Always;
        let sink = RecordingSink::default();
        let (code, _, _) = drive(&home, &["--feedback", "add dark mode"], false, "", &sink);
        assert_eq!(code, NOT_SENT);
        assert!(sink.sent.borrow().is_empty());
        let (code, _, err) = drive(&home, &["--feedback", "--yes"], false, "", &sink);
        assert_eq!(code, RUNTIME_ERROR);
        assert!(err.contains("Feedback needs text"), "{err}");
        let (code, _, _) = drive(
            &home,
            &["--feedback", "add dark mode", "--yes"],
            false,
            "",
            &sink,
        );
        assert_eq!(code, SUCCESS);
        assert_eq!(sink.sent.borrow().len(), 1);
        assert_eq!(sink.sent.borrow()[0]["kind"], "feedback");
        assert_eq!(sink.sent.borrow()[0]["summary"], "add dark mode");
    }

    #[test]
    fn dry_run_never_sends() {
        let home = temp_home("cli-dry");
        let sink = RecordingSink::default();
        let (code, out, err) = drive(&home, &["x", "--dry-run"], true, "y\n", &sink);
        assert_eq!(code, SUCCESS);
        assert!(out.contains("\"summary\": \"x\""), "{out}");
        assert!(err.contains("nothing was sent"));
        assert!(sink.sent.borrow().is_empty());
    }

    #[test]
    fn a_terminal_asks_and_only_yes_sends_the_shown_payload() {
        let home = temp_home("cli-tty");
        let sink = RecordingSink::default();
        for answer in ["\n", "n\n", "", "nope\n"] {
            let (code, out, _) = drive(&home, &["x"], true, answer, &sink);
            assert_eq!(code, NOT_SENT, "{answer:?}");
            assert!(out.contains("Send it? [y/N]"));
        }
        assert!(sink.sent.borrow().is_empty());
        let (code, out, _) = drive(&home, &["x"], true, "Y\n", &sink);
        assert_eq!(code, SUCCESS, "{out}");
        assert!(out.contains("Report sent: rpt_01JFAKE"), "{out}");
        let sent = sink.sent.borrow();
        assert_eq!(sent.len(), 1);
        let shown = &out[..out.find("This is everything").unwrap()];
        assert_eq!(
            &serde_json::from_str::<serde_json::Value>(shown).unwrap(),
            &sent[0]
        );
    }

    #[test]
    fn yes_sends_and_prints_the_id_and_marks_the_errors_reported() {
        let home = temp_home("cli-yes");
        let entry = ring::record(
            &home.root,
            "collect",
            "verify crashed",
            &redact::Redactor::default(),
            10,
        )
        .unwrap();
        let sink = RecordingSink::default();
        let (code, out, _) = drive(
            &home,
            &["x", "--last-error", "--yes", "--json"],
            false,
            "",
            &sink,
        );
        assert_eq!(code, SUCCESS);
        assert_eq!(out.trim(), r#"{"id":"rpt_01JFAKE"}"#);
        assert_eq!(sink.sent.borrow()[0]["errors"][0]["id"], entry.id.as_str());
        // Reported: the same error is never offered again.
        assert!(!ring::take_hint(&home.root, &entry, ReportsAuto::Ask, 20));
    }

    #[test]
    fn auto_always_sends_error_reports_but_still_asks_for_a_summary() {
        let mut home = temp_home("cli-always");
        home.config.reports.auto = ReportsAuto::Always;
        ring::record(
            &home.root,
            "collect",
            "verify crashed",
            &redact::Redactor::default(),
            10,
        )
        .unwrap();
        let sink = RecordingSink::default();
        let (code, out, _) = drive(&home, &["--last-error"], false, "", &sink);
        assert_eq!(code, SUCCESS, "{out}");
        assert!(out.contains("without asking"), "{out}");
        assert_eq!(sink.sent.borrow().len(), 1);
        let (code, _, _) = drive(&home, &["my words", "--last-error"], false, "", &sink);
        assert_eq!(code, NOT_SENT);
        assert_eq!(sink.sent.borrow().len(), 1, "a summary still asks");
    }

    #[test]
    fn never_refuses_before_collecting_anything() {
        let mut home = temp_home("cli-never");
        home.config.reports.auto = ReportsAuto::Never;
        let sink = RecordingSink::default();
        let (code, out, err) = drive(&home, &["x", "--yes"], false, "", &sink);
        assert_eq!(code, RUNTIME_ERROR);
        assert!(out.is_empty());
        assert!(err.contains("reports.auto = \"never\""), "{err}");
        assert!(sink.sent.borrow().is_empty());
    }

    #[test]
    fn a_refused_send_names_the_fix() {
        let home = temp_home("cli-refused");
        let sink = RecordingSink {
            fail: Some(SendError {
                code: "not_linked".into(),
                message:
                    "This key is not linked to an email yet. Run `maxplayer account link` first."
                        .into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (code, out, _) = drive(&home, &["x", "--yes", "--json"], false, "", &sink);
        assert_eq!(code, RUNTIME_ERROR);
        let answer: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(answer["error"], "not_linked");
    }
}
