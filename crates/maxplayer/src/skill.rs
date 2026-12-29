//! `maxplayer skill` — the agent-facing documentation this binary carries, and the ONE place every
//! other surface takes its pointer to it from.
//!
//! The pages are compiled in ([`pages`]), so an installed maxplayer reads the docs of its own
//! version. The website serves the latest stable release's pages: right for a first install, and
//! the fallback for an agent that has the MCP server but no shell.
//!
//! `maxplayer skill` and `maxplayer skill show` are pure: no home bootstrap, no key, no wallet, no
//! network. They must work on a box that has installed nothing but the binary, because that is the
//! moment an agent needs the docs.

use std::io::Write;
use std::path::PathBuf;

pub mod pages;
pub mod versions;

const SUCCESS: i32 = 0;
const USAGE_ERROR: i32 = 1;
const RUNTIME_ERROR: i32 = 2;

/// The site every published skill is served from, as a literal so `concat!` can derive each URL
/// from it at compile time. The ONE place the origin is spelled: every URL below is built from it.
macro_rules! site_base {
    () => {
        "https://www.maxplayer.ai"
    };
}

macro_rules! skill_url {
    ($dir:literal) => {
        concat!(site_base!(), "/.well-known/skills/", $dir, "/skill.md")
    };
}

/// The site origin (no trailing slash).
pub const SITE_BASE: &str = site_base!();

/// The orientation page: the homepage skill, which links every companion skill (buyer, seller,
/// multi-turn buying, debugging, per-box operator notes).
pub const SKILL_URL: &str = concat!(site_base!(), "/skill.md");

/// Wallet funding, MCP registration, the post_job → get_job loop.
pub const BUYER_OPERATE_SKILL_URL: &str = skill_url!("buyer-operate");

/// Stalled jobs, lapsed claims, unpaid sellers, stuck reservations.
pub const DEBUG_BUYING_SKILL_URL: &str = skill_url!("debug-buying");

/// `[swarm] enabled`, swarms, members, swarm jobs, tasks, minutes, budget.
pub const SWARM_BUYER_SKILL_URL: &str = skill_url!("swarm-buyer");

/// A team from one request: the wake-up (§5) and the trust answer (§4).
#[cfg_attr(not(feature = "wallet"), allow(dead_code))]
pub const TEAM_SETUP_SKILL_URL: &str = skill_url!("team-setup");

/// The command that prints `page`, in backticks: for text whose reader has a shell.
pub fn show_command(page: &str) -> String {
    format!("`maxplayer skill show {page}`")
}

/// The same for MCP text, where the reader may have no shell, or no `maxplayer` on its PATH (`npx`).
/// The command comes first: clients cut long descriptions, and the website can be one release off.
pub fn show_or_read(page: &str, url: &str) -> String {
    format!("run {} (cannot run it? read {url})", show_command(page))
}

/// The one-line pointer shared by `maxplayer --help`, `maxplayer doctor` and the seller first-run
/// path. One function, not three strings, so the pointer cannot be present on one surface and
/// stale on another.
pub fn docs_pointer_line() -> String {
    format!("Docs for agents: run {}", show_command("overview"))
}

/// Entry from `cli::run` for `maxplayer skill`.
///
/// With no arguments, lists the pages. `show` prints one ([`pages`]); `applied` and `check` are the
/// versioned-skills subcommands ([`versions`]). Anything else is a usage error: a flag that is
/// silently ignored teaches the wrong lesson.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    // #570: a sole `--help` prints usage to STDOUT and exits 0.
    if crate::cli::is_help_request(args) {
        write_usage(out);
        return SUCCESS;
    }
    // `maxplayer skill show --help` / `applied --help` / `check --help`: the same usage, on stdout.
    if args.len() == 2
        && matches!(args[0].as_str(), "show" | "applied" | "check")
        && args[1] == "--help"
    {
        write_usage(out);
        return SUCCESS;
    }
    match args.first().map(String::as_str) {
        None => {
            let _ = write!(out, "{}", render());
            SUCCESS
        }
        Some("show") => run_show(&args[1..], out, err),
        Some("applied") => run_applied(&args[1..], out, err),
        Some("check") => run_check(&args[1..], out, err, pages::all()),
        Some(_) => {
            write_usage(err);
            USAGE_ERROR
        }
    }
}

/// `maxplayer skill show <name>`: the page on stdout, byte for byte. What a reader needs beside it
/// goes to stderr, so a redirected file holds only the page.
fn run_show(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let refuse = |err: &mut dyn Write, message: &str| {
        let names: Vec<_> = pages::all().iter().map(pages::Page::short_name).collect();
        let _ = writeln!(
            err,
            "maxplayer skill show: {message}\nPages: {}",
            names.join(", ")
        );
        USAGE_ERROR
    };
    let [name] = args else {
        return refuse(err, "give one page name");
    };
    let Some(page) = pages::find(name) else {
        return refuse(err, &format!("no page {name:?} in this maxplayer"));
    };
    let _ = writeln!(
        err,
        "maxplayer {} docs: {}, version {}, {} KB. If your tool cuts long output, redirect it to a \
         file and read that.\n\
         Links to /.well-known/skills/<dir>/skill.md in this page: run `maxplayer skill show <dir>`.",
        maxplayer_core::version(),
        page.short_name(),
        page.version,
        page.text.len().div_ceil(1024),
    );
    match out
        .write_all(page.text.as_bytes())
        .and_then(|()| out.flush())
    {
        Ok(()) => SUCCESS,
        // `| head` closed the pipe: it has what it wanted.
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => SUCCESS,
        Err(e) => {
            let _ = writeln!(err, "maxplayer skill show: the page was cut short: {e}");
            RUNTIME_ERROR
        }
    }
}

/// The flags `applied` and `check` share, plus their positionals.
#[derive(Debug, Default)]
struct Opts {
    home: Option<PathBuf>,
    json: bool,
    positional: Vec<String>,
}

fn parse_opts(args: &[String]) -> Result<Opts, String> {
    let mut opts = Opts::default();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--home" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "missing value for --home".to_owned())?;
                opts.home = Some(PathBuf::from(value));
            }
            "--json" => opts.json = true,
            flag if flag.starts_with("--") => return Err(format!("unknown option: {flag}")),
            value => opts.positional.push(value.to_owned()),
        }
        index += 1;
    }
    Ok(opts)
}

/// The home `opts` names. An explicit `--home` must already exist: recording into a typo'd path
/// would leave the record where no later check looks. The default home is created on first use,
/// like every other command's.
fn resolve_home(opts: &Opts) -> Result<PathBuf, String> {
    match &opts.home {
        Some(path) if !path.is_dir() => Err(format!(
            "no maxplayer home at {} (check the path)",
            path.display()
        )),
        Some(path) => Ok(path.clone()),
        None => maxplayer_core::home::default_home_dir().map_err(|e| e.to_string()),
    }
}

fn usage_error(err: &mut dyn Write, message: &str) -> i32 {
    let _ = writeln!(err, "maxplayer skill: {message}");
    write_usage(err);
    USAGE_ERROR
}

/// `maxplayer skill applied <name> <version>` records; `maxplayer skill applied` lists.
fn run_applied(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let opts = match parse_opts(args) {
        Ok(opts) => opts,
        Err(message) => return usage_error(err, &message),
    };
    let (name, version) = match opts.positional.as_slice() {
        [] => (None, None),
        [name, version] => {
            // A page this binary has goes by its own name (`default` is maxplayer-overview); any
            // other well-formed name is recorded as given, for a page newer than this binary.
            let name = match pages::find(name) {
                Some(page) => page.name.clone(),
                None => match versions::normalize_name(name) {
                    Ok(name) => name,
                    Err(message) => return usage_error(err, &message),
                },
            };
            match versions::parse_version(version) {
                Ok(version) => (Some(name), Some(version)),
                Err(message) => return usage_error(err, &message),
            }
        }
        _ => {
            return usage_error(
                err,
                "`applied` takes a skill name and a version, or nothing",
            );
        }
    };
    let root = match resolve_home(&opts) {
        Ok(root) => root,
        Err(message) => {
            let _ = writeln!(err, "maxplayer skill: {message}");
            return RUNTIME_ERROR;
        }
    };
    let path = versions::applied_path(&root);

    let (Some(name), Some(version)) = (name, version) else {
        // List what is recorded.
        let applied = match versions::load(&root) {
            Ok(applied) => applied,
            Err(message) => {
                let _ = writeln!(err, "maxplayer skill: {message}");
                return RUNTIME_ERROR;
            }
        };
        if opts.json {
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_value(&applied).unwrap_or_default()
            );
        } else if applied.skills.is_empty() {
            let _ = writeln!(out, "No skill versions recorded in {}.", path.display());
        } else {
            for (name, skill) in &applied.skills {
                let _ = writeln!(out, "{name}  version {}", skill.version);
            }
        }
        return SUCCESS;
    };

    match versions::record(&root, &name, version, versions::now_secs()) {
        Ok(previous) => {
            if opts.json {
                let _ = writeln!(
                    out,
                    "{}",
                    serde_json::json!({
                        "name": name,
                        "version": version.to_string(),
                        "previous": previous.map(|p| p.to_string()),
                    })
                );
            } else {
                let was = previous.map(|p| format!(" (was {p})")).unwrap_or_default();
                let _ = writeln!(
                    out,
                    "Recorded {name} version {version}{was} in {}.\n\
                     `maxplayer skill check`, `maxplayer account status` and `maxplayer doctor` \
                     will say when an updated maxplayer brings a newer version.",
                    path.display()
                );
            }
            SUCCESS
        }
        Err(message) => {
            let _ = writeln!(err, "maxplayer skill: {message}");
            RUNTIME_ERROR
        }
    }
}

/// `maxplayer skill check`: every recorded skill against `pages`, this binary's own in production.
fn run_check(
    args: &[String],
    out: &mut dyn Write,
    err: &mut dyn Write,
    pages: &[pages::Page],
) -> i32 {
    let opts = match parse_opts(args) {
        Ok(opts) => opts,
        Err(message) => return usage_error(err, &message),
    };
    if !opts.positional.is_empty() {
        return usage_error(err, "`check` takes no arguments besides --home and --json");
    }
    let fail = |out: &mut dyn Write, err: &mut dyn Write, code: &str, message: &str| {
        if opts.json {
            let _ = writeln!(
                out,
                "{}",
                serde_json::json!({ "error": code, "message": message })
            );
        } else {
            let _ = writeln!(err, "maxplayer skill check: {message}");
        }
        RUNTIME_ERROR
    };
    let root = match resolve_home(&opts) {
        Ok(root) => root,
        Err(message) => return fail(out, err, "home", &message),
    };
    let applied = match versions::load(&root) {
        Ok(applied) => applied,
        Err(message) => return fail(out, err, "record", &message),
    };
    if applied.skills.is_empty() {
        if opts.json {
            let _ = writeln!(out, "{}", serde_json::json!({ "skills": [] }));
        } else {
            let _ = writeln!(
                out,
                "No skill versions recorded in {}. After copying part of a skill into your own \
                 instructions, run `maxplayer skill applied <name> <version>`.",
                versions::applied_path(&root).display()
            );
        }
        return SUCCESS;
    }
    let reports = versions::compare(&applied, pages);
    if opts.json {
        let skills: Vec<_> = reports.iter().map(versions::Report::to_json).collect();
        let _ = writeln!(out, "{}", serde_json::json!({ "skills": skills }));
        return SUCCESS;
    }
    for report in &reports {
        match report.action_line() {
            Some(line) => {
                let _ = writeln!(out, "{line}");
            }
            None => {
                let _ = writeln!(
                    out,
                    "{}: version {} is current.",
                    report.name, report.applied
                );
            }
        }
    }
    SUCCESS
}

/// The text `maxplayer skill` prints. Pure, so the test asserts the exact output.
pub fn render() -> String {
    let mut text = format!(
        "maxplayer {} documentation for agents: the pages of this version.\n\
         Start with:  maxplayer skill show overview\n\n",
        maxplayer_core::version()
    );
    for page in pages::all() {
        text.push_str(&format!(
            "maxplayer skill show {}\n    {}\n",
            page.short_name(),
            page.description
        ));
    }
    text.push_str(&format!(
        "\nCopied part of a page into your own instructions? Record it with `maxplayer skill \
         applied <name> <version>`; after an update, `maxplayer skill check` says what changed.\n\
         The website has the pages of the latest stable version: {SKILL_URL}\n"
    ));
    text
}

fn write_usage(out: &mut dyn Write) {
    let _ = writeln!(
        out,
        "Usage:\n  \
         maxplayer skill   # list the documentation pages this maxplayer carries\n  \
         maxplayer skill show <name>   # print one page to stdout; start with `overview`\n  \
         maxplayer skill applied <name> <version> [--home <dir>] [--json]   # record the version of a skill you copied into your own instructions (<home>/skills.json)\n  \
         maxplayer skill applied [--home <dir>] [--json]   # list the recorded versions\n  \
         maxplayer skill check [--home <dir>] [--json]   # compare the recorded versions with this maxplayer's pages\n\
         \n\
         No wallet, key or network is needed. <name> is a page's `name` (e.g. maxplayer-team-setup; the\n\
         maxplayer- prefix may be left off) or, for show, a link to it. <version> is its\n\
         `metadata.version`, a date and release number like 2026-12-17.1. `maxplayer account status` and\n\
         `maxplayer doctor` also flag a recorded skill that this maxplayer has in a newer version.\n\
         Exit codes: 0 success, 1 usage error, 2 runtime error"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn captured(tail: &[&str]) -> (i32, String, String) {
        let args: Vec<String> = tail.iter().map(|s| (*s).to_owned()).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(&args, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).expect("stdout utf8"),
            String::from_utf8(err).expect("stderr utf8"),
        )
    }

    #[test]
    fn skill_lists_every_page_with_the_overview_command_first() {
        let (code, out, err) = captured(&[]);
        assert_eq!(code, 0);
        assert!(err.is_empty(), "stderr must stay empty:\n{err}");
        assert_eq!(out, render());
        let first = out.lines().find(|line| line.contains("skill show"));
        assert!(
            first.is_some_and(|line| line.ends_with("maxplayer skill show overview")),
            "{out}"
        );
        for page in pages::all() {
            assert!(
                out.contains(&format!(
                    "\nmaxplayer skill show {}\n    {}\n",
                    page.short_name(),
                    page.description
                )),
                "{} missing:\n{out}",
                page.name
            );
        }
        assert!(out.trim_end().ends_with(SKILL_URL), "{out}");
    }

    #[test]
    fn show_prints_the_page_byte_for_byte_and_the_notes_to_stderr() {
        for page in pages::all() {
            for name in [&page.dir, &page.name] {
                let (code, out, err) = captured(&["show", name]);
                assert_eq!(code, 0, "{name}: {err}");
                assert!(out == page.text, "{name}: not the page");
                assert_eq!(err.lines().count(), 2, "{err}");
                assert!(
                    err.starts_with(&format!(
                        "maxplayer {} docs: {}, version {}, ",
                        maxplayer_core::version(),
                        page.short_name(),
                        page.version
                    )),
                    "{err}"
                );
            }
        }
    }

    #[test]
    fn show_refuses_a_bad_name_and_lists_the_pages() {
        for tail in [
            &["show"][..],
            &["show", "../etc"],
            &["show", "nope"],
            &["show", "team-setup", "team-operate"],
        ] {
            let (code, out, err) = captured(tail);
            assert_eq!(code, 1, "{tail:?}");
            assert!(out.is_empty(), "{tail:?}");
            for page in pages::all() {
                assert!(err.contains(page.short_name()), "{tail:?}: {err}");
            }
        }
    }

    // A full disk must not look like a whole page; a closed pipe (`| head`) is not an error.
    #[test]
    fn show_fails_when_the_page_cannot_be_written() {
        struct Failing(std::io::ErrorKind);
        impl Write for Failing {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(self.0.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for (kind, want) in [
            (std::io::ErrorKind::StorageFull, 2),
            (std::io::ErrorKind::BrokenPipe, 0),
        ] {
            let mut err = Vec::new();
            let args = ["overview".to_owned()];
            assert_eq!(
                run_show(&args, &mut Failing(kind), &mut err),
                want,
                "{kind:?}"
            );
        }
    }

    // Each pointer names a page by command and by URL. Both must be the same page of this binary,
    // so a renamed or removed page fails here, not on an agent's first read.
    #[test]
    fn every_pointer_command_and_url_name_the_same_page() {
        for (name, url) in [
            ("overview", SKILL_URL),
            ("buyer-operate", BUYER_OPERATE_SKILL_URL),
            ("debug-buying", DEBUG_BUYING_SKILL_URL),
            ("swarm-buyer", SWARM_BUYER_SKILL_URL),
            ("team-setup", TEAM_SETUP_SKILL_URL),
        ] {
            let page = pages::find(name).unwrap_or_else(|| panic!("no page {name}"));
            assert_eq!(page.short_name(), name);
            assert_eq!(pages::find(url), Some(page), "{url}");
        }
        // The seller's runsc fix (maxplayer-core) names this one.
        assert!(pages::find("debug-selling").is_some());
    }

    #[test]
    fn docs_pointer_line_is_one_line_with_the_overview_command() {
        assert_eq!(
            docs_pointer_line(),
            "Docs for agents: run `maxplayer skill show overview`"
        );
    }

    #[test]
    fn skill_help_prints_usage_to_stdout_and_stray_arguments_are_refused() {
        let (code, out, err) = captured(&["--help"]);
        assert_eq!(code, 0);
        assert!(out.contains("Usage:") && out.contains("maxplayer skill"));
        assert!(err.is_empty());

        let (code, out, err) = captured(&["--verbose"]);
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.contains("Usage:"));

        for sub in ["show", "applied", "check"] {
            let (code, out, err) = captured(&[sub, "--help"]);
            assert_eq!(code, 0, "{sub} --help");
            assert!(
                out.contains("maxplayer skill applied <name> <version>"),
                "{out}"
            );
            assert!(err.is_empty());
        }
    }

    fn home_args<'a>(home: &'a str, tail: &[&'a str]) -> Vec<String> {
        let mut args: Vec<String> = tail.iter().map(|s| (*s).to_owned()).collect();
        args.push("--home".to_owned());
        args.push(home.to_owned());
        args
    }

    fn run_args(args: &[String]) -> (i32, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(args, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn check_with(args: &[String], pages: &[pages::Page]) -> (i32, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_check(args, &mut out, &mut err, pages);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn applied_records_lists_and_replaces_a_version() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();

        let (code, out, _) = run_args(&home_args(home, &["applied"]));
        assert_eq!(code, 0);
        assert!(out.starts_with("No skill versions recorded"), "{out}");

        let (code, out, err) =
            run_args(&home_args(home, &["applied", "team-setup", "2026-12-17.1"]));
        assert_eq!(code, 0, "{err}");
        assert!(
            out.contains("Recorded maxplayer-team-setup version 2026-12-17.1 in"),
            "{out}"
        );

        let (code, out, _) = run_args(&home_args(
            home,
            &["applied", "maxplayer-team-setup", "2026-12-18.2", "--json"],
        ));
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(value["version"], "2026-12-18.2");
        assert_eq!(value["previous"], "2026-12-17.1");

        let (_, out, _) = run_args(&home_args(home, &["applied"]));
        assert_eq!(out, "maxplayer-team-setup  version 2026-12-18.2\n");

        // The folder name of the one page that has another name.
        let (code, out, _) = run_args(&home_args(home, &["applied", "default", "2026-12-17.1"]));
        assert_eq!(code, 0);
        assert!(out.contains("Recorded maxplayer-overview version"), "{out}");
    }

    #[test]
    fn applied_refuses_bad_input_and_a_missing_explicit_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();
        for tail in [
            &["applied", "team-setup"][..],
            &["applied", "team-setup", "1"],
            &["applied", "team-setup", "2026-12-17"],
            &["applied", "../etc", "2026-12-17.1"],
            &["applied", "team-setup", "2026-12-17.1", "extra"],
            &["applied", "team-setup", "2026-12-17.1", "--force"],
        ] {
            let (code, out, err) = run_args(&home_args(home, tail));
            assert_eq!(code, 1, "{tail:?}: {err}");
            assert!(out.is_empty());
        }
        assert!(!dir.path().join(versions::APPLIED_FILE).exists());

        let missing = dir.path().join("typo");
        let (code, _, err) = run_args(&home_args(
            missing.to_str().unwrap(),
            &["applied", "team-setup", "2026-12-17.1"],
        ));
        assert_eq!(code, 2);
        assert!(err.contains("no maxplayer home"), "{err}");
        assert!(!missing.exists(), "a typo'd --home must not be created");
    }

    #[test]
    fn check_says_what_to_update_and_reports_json() {
        let dir = tempfile::tempdir().unwrap();
        let v = |text: &str| versions::parse_version(text).unwrap();
        let home = dir.path().to_str().unwrap();
        let page = |dir: &str, version: &str| pages::Page {
            dir: dir.to_owned(),
            name: format!("maxplayer-{dir}"),
            description: String::new(),
            version: v(version),
            text: "",
        };
        let pages = [
            page("team-setup", "2026-12-18.1"),
            page("team-operate", "2026-12-17.3"),
        ];

        let (code, out, _) = check_with(&home_args(home, &[]), &pages);
        assert_eq!(code, 0);
        assert!(out.starts_with("No skill versions recorded"), "{out}");

        versions::record(dir.path(), "maxplayer-team-setup", v("2026-12-17.1"), 0).unwrap();
        versions::record(dir.path(), "maxplayer-team-operate", v("2026-12-17.3"), 0).unwrap();

        let (code, out, err) = check_with(&home_args(home, &[]), &pages);
        assert_eq!(code, 0, "{err}");
        assert!(
            out.contains("maxplayer-team-operate: version 2026-12-17.3 is current."),
            "{out}"
        );
        assert!(
            out.contains(
                "maxplayer-team-setup: version 2026-12-18.1 is in this maxplayer (you applied \
                 2026-12-17.1). Run `maxplayer skill show team-setup`"
            ),
            "{out}"
        );

        let (code, out, _) = check_with(&home_args(home, &["--json"]), &pages);
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let setup = value["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "maxplayer-team-setup")
            .unwrap();
        assert_eq!(
            *setup,
            serde_json::json!({
                "name": "maxplayer-team-setup",
                "state": "newer",
                "applied": "2026-12-17.1",
                "current": "2026-12-18.1",
                "url": TEAM_SETUP_SKILL_URL,
            })
        );
    }
}
