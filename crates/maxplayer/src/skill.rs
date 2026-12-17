//! `maxplayer skill` — where the agent-facing documentation lives, and the ONE constant every
//! other surface prints that pointer from.
//!
//! Before this module, the whole binary carried exactly one route to the docs: the MCP
//! `initialize.instructions` text in `mcp.rs`. A buyer that registers `maxplayer mcp` was told
//! where the guides are; nobody else ever was — not `maxplayer --help`, not `maxplayer doctor`,
//! not a seller configuring a new seat — and `mcp.rs` itself records that an MCP client may
//! discard `instructions`. An operator whose box never touches MCP (a seller-only seat, or an
//! agent that drives the CLI directly) therefore had no route at all.
//!
//! The URL text is deliberately a single constant, referenced from every path that prints it and
//! asserted against by every test that guards it. Two copies of a URL drift silently — the web
//! build already refuses to keep a second copy of `skill.md` for exactly this reason
//! (`web/app/scripts/build.mjs`, the `/skill.md` alias comment).
//!
//! `maxplayer skill` itself is pure: no home bootstrap, no key, no wallet, no network. It must
//! work on a box that has installed nothing but the binary, because that is the moment an agent
//! needs the pointer.

use std::io::Write;
use std::path::PathBuf;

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

/// The site path of a published skill, as `web/app/.well-known/skills/index.json` lists it.
macro_rules! skill_path {
    ($name:literal) => {
        concat!("/.well-known/skills/", $name, "/skill.md")
    };
}

/// The site origin (no trailing slash). Exposed so tests can assert every URL derives from it.
pub const SITE_BASE: &str = site_base!();

/// The orientation page: the homepage skill, which links every companion skill (buyer, seller,
/// multi-turn buying, debugging, per-box operator notes). Also the URL the MCP handshake points at.
pub const SKILL_URL: &str = concat!(site_base!(), "/skill.md");

/// The machine-readable inventory of every published skill: `{name, description, path}` entries.
pub const SKILL_INDEX_URL: &str = concat!(site_base!(), "/.well-known/skills/index.json");

/// Site path of the buyer setup/operation skill (`maxplayer-buyer-operate`).
pub const BUYER_OPERATE_SKILL_PATH: &str = skill_path!("buyer-operate");

/// The buyer setup/operation skill: wallet funding, MCP registration, the post_job → get_job loop.
/// The MCP `post_job` description LEADS with it, and the first successful post_job result of each
/// MCP server process carries it (`mcp.rs`).
pub const BUYER_OPERATE_SKILL_URL: &str = concat!(site_base!(), skill_path!("buyer-operate"));

/// Site path of the buyer debugging skill (`maxplayer-debug-buying`).
pub const DEBUG_BUYING_SKILL_PATH: &str = skill_path!("debug-buying");

/// The buyer debugging skill: stalled jobs, lapsed claims, unpaid sellers, stuck reservations. The
/// MCP `collect` description LEADS with it, and every MCP tool error result points at it (`mcp.rs`).
pub const DEBUG_BUYING_SKILL_URL: &str = concat!(site_base!(), skill_path!("debug-buying"));

/// Site path of the swarm buyer skill (`maxplayer-swarm-buyer`).
pub const SWARM_BUYER_SKILL_PATH: &str = skill_path!("swarm-buyer");

/// The swarm buyer skill: `[swarm] enabled`, swarms, members, swarm jobs, tasks, minutes, budget.
/// The MCP `swarm_create` and `swarm_job_create` descriptions LEAD with it (`mcp.rs`), listed only
/// with `[swarm] enabled`.
pub const SWARM_BUYER_SKILL_URL: &str = concat!(site_base!(), skill_path!("swarm-buyer"));

/// The one-line pointer shared by `maxplayer --help`, `maxplayer doctor` and the seller first-run
/// path. One function, not three strings, so the pointer cannot be present on one surface and
/// stale on another.
pub fn docs_pointer_line() -> String {
    format!("Docs for agents: {SKILL_URL}  (or run `maxplayer skill`)")
}

/// Entry from `cli::run` for `maxplayer skill`.
///
/// With no arguments, prints a few lines of plain text an agent can act on: the orientation URL,
/// the skill index, and what to do with them — unchanged, and still pure. `applied` and `check`
/// are the versioned-skills subcommands ([`versions`]). Anything else is a usage error: a flag
/// that is silently ignored teaches the wrong lesson.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    // #570: a sole `--help` prints usage to STDOUT and exits 0.
    if crate::cli::is_help_request(args) {
        write_usage(out);
        return SUCCESS;
    }
    // `maxplayer skill applied --help` / `check --help`: the same usage, on stdout.
    if args.len() == 2 && matches!(args[0].as_str(), "applied" | "check") && args[1] == "--help" {
        write_usage(out);
        return SUCCESS;
    }
    match args.first().map(String::as_str) {
        None => {
            let _ = write!(out, "{}", render());
            SUCCESS
        }
        Some("applied") => run_applied(&args[1..], out, err),
        Some("check") => run_check(&args[1..], out, err, &versions::fetch_published),
        Some(_) => {
            write_usage(err);
            USAGE_ERROR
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
            let name = match versions::normalize_name(name) {
                Ok(name) => name,
                Err(message) => return usage_error(err, &message),
            };
            match versions::parse_version(version) {
                Ok(version) => (Some(name), Some(version)),
                Err(message) => return usage_error(err, &message),
            }
        }
        _ => return usage_error(err, "`applied` takes a skill name and a version, or nothing"),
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
                let was = previous
                    .map(|p| format!(" (was {p})"))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "Recorded {name} version {version}{was} in {}.\n\
                     `maxplayer skill check`, `maxplayer account status` and `maxplayer doctor` \
                     will say when a newer version is out.",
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

/// `maxplayer skill check`: every recorded skill against the published index. `fetch` is
/// [`versions::fetch_published`] in production; a parameter so tests need no network or env.
fn run_check(
    args: &[String],
    out: &mut dyn Write,
    err: &mut dyn Write,
    fetch: &dyn Fn() -> Option<Result<Vec<versions::Published>, String>>,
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
    let published = match fetch() {
        Some(Ok(published)) => published,
        Some(Err(message)) => return fail(out, err, "skill_index_unavailable", &message),
        None if versions::index_url().is_none() => {
            return fail(
                out,
                err,
                "skill_index_disabled",
                &format!("the check is off ({} is empty)", versions::SKILL_INDEX_ENV),
            );
        }
        None => {
            return fail(
                out,
                err,
                "unsupported_build",
                "this build has no network client (rebuild with default features)",
            );
        }
    };
    let reports = versions::compare(&applied, &published);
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
                let note = match report.state {
                    versions::State::Unversioned => " (the index has no version for it)",
                    _ => "",
                };
                let _ = writeln!(
                    out,
                    "{}: version {} is current{note}.",
                    report.name, report.applied
                );
            }
        }
    }
    SUCCESS
}

/// The text `maxplayer skill` prints. Pure, so the test asserts the exact output.
pub fn render() -> String {
    format!(
        "maxplayer documentation for agents\n\
         \x20 orientation:  {SKILL_URL}\n\
         \x20 skill index:  {SKILL_INDEX_URL}\n\
         Fetch the orientation page first: it links every companion skill (buyer setup, seller \
         setup, multi-turn buying, debugging, and per-box operator notes). The index lists the same \
         skills as machine-readable {{name, description, version, path}} entries.\n\
         Copied part of a skill into your own instructions? Record it with `maxplayer skill \
         applied <name> <version>`; `maxplayer skill check` then says when a newer version is out.\n"
    )
}

fn write_usage(out: &mut dyn Write) {
    let _ = writeln!(
        out,
        "Usage:\n  \
         maxplayer skill   # print where the agent documentation lives (orientation URL + skill index); needs no wallet, key or network\n  \
         maxplayer skill applied <name> <version> [--home <dir>] [--json]   # record the version of a skill you copied into your own instructions (<home>/skills.json)\n  \
         maxplayer skill applied [--home <dir>] [--json]   # list the recorded versions\n  \
         maxplayer skill check [--home <dir>] [--json]   # compare the recorded versions with the published skill index\n\
         \n\
         <name> is the skill's `name` (e.g. maxplayer-team-setup; the maxplayer- prefix may be left off) and\n\
         <version> its `metadata.version`, a date and release number like 2026-12-17.1. `maxplayer account status` and `maxplayer doctor` also flag a\n\
         recorded skill with a newer version. Index: {SKILL_INDEX_URL} ({} overrides it; empty = off).\n\
         Exit codes: 0 success, 1 usage error, 2 runtime error (check: the index could not be read)",
        versions::SKILL_INDEX_ENV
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
    fn skill_prints_both_urls_to_stdout_and_nothing_else_happens() {
        let (code, out, err) = captured(&[]);
        assert_eq!(code, 0);
        assert!(err.is_empty(), "stderr must stay empty:\n{err}");
        assert_eq!(out, render());
        assert!(out.contains(SKILL_URL), "orientation URL missing:\n{out}");
        assert!(
            out.contains(SKILL_INDEX_URL),
            "skill index URL missing:\n{out}"
        );
        // Plain text an agent can act on: the two URLs each sit on their own line.
        assert!(
            out.lines()
                .any(|line| line.trim_start().starts_with("orientation:"))
        );
        assert!(
            out.lines()
                .any(|line| line.trim_start().starts_with("skill index:"))
        );
    }

    #[test]
    fn skill_index_url_is_under_the_same_origin_as_the_orientation_page() {
        // The index is derived by the web build from the same tree that publishes /skill.md; a
        // pointer to some other origin would send an agent to an inventory that is not this one.
        let origin = "https://www.maxplayer.ai/";
        assert!(SKILL_URL.starts_with(origin));
        assert!(SKILL_INDEX_URL.starts_with(origin));
    }

    // The specific skill URLs the MCP surface links are the site base + the published path, never a
    // second hand-typed copy of either.
    #[test]
    fn specific_skill_urls_are_the_site_base_plus_their_published_path() {
        assert_eq!(SITE_BASE, "https://www.maxplayer.ai");
        assert_eq!(
            BUYER_OPERATE_SKILL_URL,
            format!("{SITE_BASE}{BUYER_OPERATE_SKILL_PATH}")
        );
        assert_eq!(
            DEBUG_BUYING_SKILL_URL,
            format!("{SITE_BASE}{DEBUG_BUYING_SKILL_PATH}")
        );
        assert_eq!(
            BUYER_OPERATE_SKILL_URL,
            "https://www.maxplayer.ai/.well-known/skills/buyer-operate/skill.md"
        );
        assert_eq!(
            DEBUG_BUYING_SKILL_URL,
            "https://www.maxplayer.ai/.well-known/skills/debug-buying/skill.md"
        );
        assert_eq!(
            SWARM_BUYER_SKILL_URL,
            format!("{SITE_BASE}{SWARM_BUYER_SKILL_PATH}")
        );
        assert_eq!(
            SWARM_BUYER_SKILL_URL,
            "https://www.maxplayer.ai/.well-known/skills/swarm-buyer/skill.md"
        );
        assert_eq!(SKILL_URL, format!("{SITE_BASE}/skill.md"));
        assert_eq!(
            SKILL_INDEX_URL,
            format!("{SITE_BASE}/.well-known/skills/index.json")
        );
    }

    // Link-rot guard: every skill the MCP surface links by path must be listed in the published
    // inventory (`web/app/.well-known/skills/index.json`, compiled in so a move fails the build of
    // this test) and its file must exist in the tree the site is built from. Renaming or removing
    // either skill without updating these constants fails here, not on an agent's first fetch.
    #[test]
    fn linked_skill_paths_exist_in_the_published_skill_index() {
        let index: serde_json::Value = serde_json::from_str(include_str!(
            "../../../web/app/.well-known/skills/index.json"
        ))
        .expect("index.json parses");
        let listed: Vec<&str> = index["skills"]
            .as_array()
            .expect("index.json has a skills array")
            .iter()
            .filter_map(|skill| skill["path"].as_str())
            .collect();
        let web_app = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/app");
        for path in [
            BUYER_OPERATE_SKILL_PATH,
            DEBUG_BUYING_SKILL_PATH,
            SWARM_BUYER_SKILL_PATH,
        ] {
            assert!(
                listed.contains(&path),
                "{path} is not listed in web/app/.well-known/skills/index.json: {listed:?}"
            );
            let file = web_app.join(path.trim_start_matches('/'));
            assert!(file.is_file(), "{} does not exist", file.display());
        }
    }

    #[test]
    fn docs_pointer_line_carries_the_shared_url_and_names_the_subcommand() {
        let line = docs_pointer_line();
        assert!(line.contains(SKILL_URL));
        assert!(line.contains("maxplayer skill"));
        assert!(!line.contains('\n'), "the pointer is ONE line: {line:?}");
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

        for sub in ["applied", "check"] {
            let (code, out, err) = captured(&[sub, "--help"]);
            assert_eq!(code, 0, "{sub} --help");
            assert!(out.contains("maxplayer skill applied <name> <version>"), "{out}");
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

    fn check_with(
        args: &[String],
        published: Option<Result<Vec<versions::Published>, String>>,
    ) -> (i32, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let fetch = move || published.clone();
        let code = run_check(args, &mut out, &mut err, &fetch);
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
    fn check_with_nothing_recorded_never_fetches() {
        let dir = tempfile::tempdir().unwrap();
        let args = home_args(dir.path().to_str().unwrap(), &[]);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let fetch = || -> Option<Result<Vec<versions::Published>, String>> {
            panic!("nothing is recorded, so nothing may be fetched")
        };
        assert_eq!(run_check(&args, &mut out, &mut err, &fetch), 0);
        assert!(String::from_utf8(out).unwrap().starts_with("No skill versions recorded"));
    }

    #[test]
    fn check_says_what_to_update_and_reports_json() {
        let dir = tempfile::tempdir().unwrap();
        let v = |text: &str| versions::parse_version(text).unwrap();
        versions::record(dir.path(), "maxplayer-team-setup", v("2026-12-17.1"), 0).unwrap();
        versions::record(dir.path(), "maxplayer-team-operate", v("2026-12-17.3"), 0).unwrap();
        let page = |name: &str, version: &str| versions::Published {
            name: name.to_owned(),
            version: Some(v(version)),
            url: format!("https://www.maxplayer.ai/.well-known/skills/{name}/skill.md"),
        };
        let index = vec![
            page("maxplayer-team-setup", "2026-12-18.1"),
            page("maxplayer-team-operate", "2026-12-17.3"),
        ];
        let home = dir.path().to_str().unwrap();

        let (code, out, err) = check_with(&home_args(home, &[]), Some(Ok(index.clone())));
        assert_eq!(code, 0, "{err}");
        assert!(
            out.contains("maxplayer-team-operate: version 2026-12-17.3 is current."),
            "{out}"
        );
        assert!(
            out.contains("maxplayer-team-setup: version 2026-12-18.1 is out (you applied 2026-12-17.1)"),
            "{out}"
        );

        let (code, out, _) = check_with(&home_args(home, &["--json"]), Some(Ok(index)));
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let setup = value["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "maxplayer-team-setup")
            .unwrap();
        assert_eq!(setup["state"], "newer");
        assert_eq!(setup["applied"], "2026-12-17.1");
        assert_eq!(setup["current"], "2026-12-18.1");

        // An unreadable index is the one place this is an error.
        let (code, out, err) =
            check_with(&home_args(home, &[]), Some(Err("timed out after 5s".into())));
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert!(err.contains("timed out"), "{err}");
        let (code, out, _) =
            check_with(&home_args(home, &["--json"]), Some(Err("timed out".into())));
        assert_eq!(code, 2);
        assert!(out.contains("skill_index_unavailable"), "{out}");
    }
}
