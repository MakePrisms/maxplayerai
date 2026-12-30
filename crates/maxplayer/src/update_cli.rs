//! `maxplayer update`: replace this binary with the latest stable release (issue #383).
//!
//! The download, SHA256SUMS check, version proof and atomic rename are the ones `maxplayer mint
//! install` uses ([`crate::mint_cli::fetch_verify_commit`]), for the asset `install.sh` installs.
//! What is specific to replacing `maxplayer` itself:
//!
//! - The file replaced is the one this process runs from, symlinks resolved, so a symlink on PATH
//!   keeps pointing at it.
//! - Only a NEWER stable release is installed. GitHub's `releases/latest` never names a pre-release,
//!   and an rc build ahead of it is left alone.
//! - A global npm install is updated through npm ([`crate::npm_install`]). An install another tool or
//!   a project owns is not touched: it gets the command to run instead.
//! - `maxplayer update auto on` makes this automatic ([`crate::auto_update`]).
//! - Nothing is restarted. A running daemon keeps the old file's inode until the user restarts it.

use std::io::Write;
use std::path::{Path, PathBuf};

use maxplayer_core::home;

use crate::auto_update::Setting;
use crate::mint_cli::{
    CommitError, Fingerprint, INSTALL_SH_UPDATE, Latest, Product, RELEASE_DOWNLOAD_BASE, Source,
    VERSION, fetch_verify_commit, fingerprint, installed_exe, latest_release, mint_is_older_than,
    release_platform, remove_stale_stages, shell_quote, stamp_after,
};
use crate::npm_install::{self, NpmInstall};

const SUCCESS: i32 = 0;
const USAGE_ERROR: i32 = 1;
const RUNTIME_ERROR: i32 = 2;

/// The executable, and the stem of its release asset.
const BIN: &str = "maxplayer";

fn write_usage(out: &mut dyn Write) {
    let _ = writeln!(
        out,
        "Usage:\n\
         \x20 maxplayer update [--from <url>]\n\
         \x20 maxplayer update auto [on [--rc]|off] [--home <dir>]\n\
         \n\
         Replaces this maxplayer binary with the latest stable release for this platform. The\n\
         download is checked against the release's SHA256SUMS and must report the release's version\n\
         before it replaces anything, in one rename. When this binary is already at that version or\n\
         newer (a release candidate, for example), nothing changes.\n\
         \n\
         It restarts nothing: a running buyer daemon, seller daemon or `team watch` keeps the old\n\
         version until you restart it, and `maxplayer doctor` names each one that still does.\n\
         \n\
         A global npm install (`npm install -g maxplayer`) is updated by npm, to the same version.\n\
         An npm install in a project, npx, pnpm, yarn, bun, Volta and nix are not changed: the way to\n\
         update them is printed instead.\n\
         \n\
         auto: with `on`, newer stable releases are installed the same way (`auto_update` in\n\
         config.toml, off by default). A running buyer daemon, seller daemon or `team watch` checks\n\
         every 6 hours. Without one, `team inbox` and `team send` start the check in the background\n\
         and do not wait for it. You still restart a daemon yourself. Without on or off: the setting\n\
         and the last check. `on --rc` installs release candidates too (`auto_update_rc`); `on`\n\
         goes back to stable releases only.\n\
         \n\
         --from: download from this release directory instead of\n\
         \x20       {RELEASE_DOWNLOAD_BASE}/v<latest> (https:// or file://). Not for an npm install.\n\
         Exit codes: 0 updated or nothing to update, 1 usage error, 2 not updated (the message says\n\
         why; the installed binary is unchanged)."
    );
}

pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if crate::cli::is_help_request(args) {
        write_usage(out);
        return SUCCESS;
    }
    if args.first().map(String::as_str) == Some("auto") {
        return match parse_auto(&args[1..]) {
            Ok((set, home)) => crate::auto_update::command(set, home, out, err),
            Err(message) => {
                let _ = writeln!(err, "{message}");
                write_usage(err);
                USAGE_ERROR
            }
        };
    }
    let from = match args {
        [] => None,
        [flag, url] if flag == "--from" => match Source::parse(url) {
            Ok(source) => Some(source),
            Err(message) => {
                let _ = writeln!(err, "{message}");
                return USAGE_ERROR;
            }
        },
        _ => {
            write_usage(err);
            return USAGE_ERROR;
        }
    };
    match update(from, out, err) {
        Ok(()) => SUCCESS,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            RUNTIME_ERROR
        }
    }
}

/// `[on [--rc]|off] [--home <dir>]`: `Some` sets, `None` prints.
fn parse_auto(args: &[String]) -> Result<(Option<Setting>, Option<PathBuf>), String> {
    let (mut set, mut rc, mut home) = (None, false, None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "on" if set.is_none() => set = Some(Setting::Stable),
            "off" if set.is_none() => set = Some(Setting::Off),
            "--rc" if !rc => rc = true,
            "--home" if home.is_none() => {
                home = Some(PathBuf::from(args.next().ok_or("--home requires a value")?));
            }
            other => return Err(format!("update auto takes on or off (once), not {other}")),
        }
    }
    if rc {
        if set != Some(Setting::Stable) {
            return Err("--rc goes with on: maxplayer update auto on --rc".to_owned());
        }
        set = Some(Setting::WithRc);
    }
    Ok((set, home))
}

fn update(from: Option<Source>, out: &mut dyn Write, err: &mut dyn Write) -> Result<(), String> {
    let target = installed_exe()
        .map_err(|e| format!("could not find the file this maxplayer runs from: {e}"))?;
    let before = fingerprint(&target);
    if from.is_some() && npm_install::find(&target).is_some() {
        return Err(
            "--from is not for an npm install: npm takes the release from its registry. \
                    Nothing was changed."
                .to_owned(),
        );
    }

    let latest = latest_release(false);
    let version = match &latest {
        Latest::Found(_) => match latest.newer() {
            Some(version) => version,
            None => {
                let _ = writeln!(
                    out,
                    "Nothing to update: the latest release is {}.",
                    latest.describe()
                );
                return Ok(());
            }
        },
        Latest::NotChecked(why) | Latest::Failed(why) => {
            return Err(format!(
                "could not look up the latest maxplayer release ({why}); nothing was changed"
            ));
        }
    };
    let (line, warnings) =
        install_release(&target, before, version, VERSION, from, &|| Ok(()), out)?;
    // The binary is in place from here on: what follows can warn, never undo it.
    for warning in warnings {
        let _ = writeln!(err, "warning: {warning}");
    }
    let _ = writeln!(
        out,
        "Updated {} from {BIN} {VERSION} to {line}.\n\
         Release notes: {}",
        target.display(),
        release_notes_url(version)
    );
    let running = home::default_home_dir()
        .map(|root| crate::doctor::running_daemons(&root))
        .unwrap_or_default();
    let _ = writeln!(out, "{}", restart_note(&running));
    if mint_is_older_than(version) {
        let _ = writeln!(out, "{MINT_REMINDER}");
    }
    let _ = writeln!(out, "{SKILL_REMINDER}");
    Ok(())
}

pub(crate) const MINT_REMINDER: &str = "maxplayer-mint is version-locked to maxplayer: run \
     `maxplayer mint upgrade`, then restart the mint.";

/// The new binary carries the pages of its version, so this is when a copied one can be stale.
const SKILL_REMINDER: &str =
    "If you copied parts of the docs into your own instructions, run `maxplayer skill check`.";

pub(crate) fn release_notes_url(version: &str) -> String {
    format!("https://github.com/MakePrisms/maxplayerai/releases/tag/v{version}")
}

/// Put release `version` at `target`, which reports `installed` and looked like `before` when the
/// caller decided to replace it. `still_wanted` is asked after the download, right before the file is
/// replaced. Returns the new version line and non-fatal warnings; on any error
/// the installed binary is unchanged.
pub(crate) fn install_release(
    target: &Path,
    before: Option<Fingerprint>,
    version: &str,
    installed: &str,
    from: Option<Source>,
    still_wanted: &dyn Fn() -> Result<(), String>,
    out: &mut dyn Write,
) -> Result<(String, Vec<String>), String> {
    if let Some(how) = not_updatable(target) {
        return Err(format!(
            "maxplayer {version} is available (you have {installed}), but {how}. Nothing was changed."
        ));
    }
    let unchanged = || {
        still_wanted()?;
        if fingerprint(target) == before {
            Ok(())
        } else {
            Err(format!(
                "{} changed while {BIN} {version} was downloading; nothing was replaced. Check \
                 `{BIN} --version` and run `{BIN} update` again if it is still older.",
                target.display()
            ))
        }
    };
    if let Some(NpmInstall::Global(npm)) = npm_install::find(target) {
        let _ = writeln!(out, "Installing {BIN} {version} with npm.");
        npm.install(version, &unchanged)?;
        return Ok((format!("{BIN} {version}"), Vec::new()));
    }
    let platform = release_platform().ok_or_else(|| {
        format!(
            "no {BIN} release for {}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let bin_dir = target
        .parent()
        .ok_or_else(|| format!("{} has no directory", target.display()))?;
    remove_stale_stages(bin_dir, BIN);
    let source = match from {
        Some(source) => source,
        None => Source::parse(&format!("{RELEASE_DOWNLOAD_BASE}/v{version}"))?,
    };
    let product = Product {
        bin: BIN,
        version,
        is_release: is_release_line,
        expected: format!("`{BIN} {version} (<commit>)` release line"),
    };
    fetch_verify_commit(
        &product, &source, platform, bin_dir, target, true, &unchanged, out,
    )
    .map_err(|e| match e {
        CommitError::Exists => format!("could not replace {}", target.display()),
        CommitError::Other(message) => message,
    })
}

/// Exactly the line a released `maxplayer` prints: `maxplayer <version> (<40-hex commit>)`, as
/// `scripts/verify-release-version.sh` holds every release to it.
fn is_release_line(line: &str, version: &str) -> bool {
    stamp_after(line, &format!("{BIN} {version} ")) == Some("")
}

/// How to update an install whose files belong to another tool or to a project: replacing them
/// behind its back would leave it describing a version that is no longer there.
pub(crate) fn owned_by_another_tool(target: &Path) -> Option<String> {
    if target.starts_with("/nix/store") {
        return Some(format!(
            "nix installed it: update it there, or install the release with `{INSTALL_SH_UPDATE}`"
        ));
    }
    match npm_install::find(target)? {
        NpmInstall::Global(_) => None,
        NpmInstall::Other(how) => Some(how),
    }
}

/// Why this user's maxplayer cannot replace the install at `target`, and what to do instead.
pub(crate) fn not_updatable(target: &Path) -> Option<String> {
    if let Some(how) = owned_by_another_tool(target) {
        return Some(how);
    }
    let dirs = match npm_install::find(target) {
        Some(NpmInstall::Global(npm)) => npm.dirs(),
        // The new file is staged next to the old one.
        _ => target.parent().map(Path::to_owned).into_iter().collect(),
    };
    let dir = dirs.into_iter().find(|dir| !writable(dir))?;
    Some(format!(
        "this user cannot write to {}: run `{} update` as the user who installed it",
        dir.display(),
        shell_quote(target)
    ))
}

fn writable(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: a valid NUL-terminated path that outlives the call; access only reads it.
    unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// What still runs the old version. `running` is this home's daemons; other homes on this binary
/// are only covered by the general sentence.
fn restart_note(running: &[(&'static str, Option<u32>)]) -> String {
    let general = format!(
        "Nothing was restarted: a buyer daemon, seller daemon or `team watch` that is already \
         running keeps {VERSION} until you restart it."
    );
    if running.is_empty() {
        return general;
    }
    let names: Vec<String> = running
        .iter()
        .map(|(role, pid)| match pid {
            Some(pid) => format!("the {role} daemon (pid {pid})"),
            None => format!("the {role} daemon"),
        })
        .collect();
    format!(
        "{general} On this home that is {}; `maxplayer doctor` says how to restart it safely.",
        names.join(" and ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn only_the_exact_release_line_is_accepted() {
        let ok = |line: &str| is_release_line(line, "0.9.0");
        assert!(ok(&format!("maxplayer 0.9.0 ({COMMIT})")));
        for line in [
            "maxplayer 0.9.0".to_owned(),
            "maxplayer 0.9.0 (unknown)".to_owned(),
            format!("maxplayer 0.9.0 ({COMMIT}-dirty)"),
            format!("maxplayer 0.9.0 ({COMMIT} release)"),
            format!("maxplayer 0.9.0-rc1 ({COMMIT})"),
            format!("maxplayer 0.9.1 ({COMMIT})"),
            format!("maxplayer-mint 0.9.0 ({COMMIT} release)"),
            String::new(),
        ] {
            assert!(!ok(&line), "{line}");
        }
    }

    #[test]
    fn an_install_is_left_to_the_tool_or_project_that_owns_it() {
        let how = |path: &str| owned_by_another_tool(Path::new(path));
        let payload = "node_modules/@maxplayerai/linux-x64/bin/maxplayer";
        assert_eq!(
            how(&format!("/usr/lib/node_modules/maxplayer/{payload}")),
            None
        );
        assert!(
            how(&format!("/home/a/app/{payload}"))
                .unwrap()
                .contains("the project in /home/a/app")
        );
        assert!(
            how("/nix/store/abc-maxplayer/bin/maxplayer")
                .unwrap()
                .contains("nix")
        );
        assert_eq!(how("/home/a/.local/bin/maxplayer"), None);
    }

    #[test]
    fn the_restart_note_names_this_homes_daemons() {
        assert!(restart_note(&[]).contains("until you restart it"));
        let note = restart_note(&[("seller", Some(41)), ("buyer", None)]);
        assert!(
            note.contains("the seller daemon (pid 41) and the buyer daemon"),
            "{note}"
        );
        assert!(note.contains("maxplayer doctor"), "{note}");
    }

    #[test]
    fn rc_is_only_taken_with_on() {
        let parse = |args: &str| {
            let args: Vec<String> = args.split_whitespace().map(str::to_owned).collect();
            parse_auto(&args).map(|(set, _)| set)
        };
        assert_eq!(parse(""), Ok(None));
        assert_eq!(parse("on"), Ok(Some(Setting::Stable)));
        assert_eq!(parse("off"), Ok(Some(Setting::Off)));
        assert_eq!(parse("on --rc"), Ok(Some(Setting::WithRc)));
        assert_eq!(parse("--rc --home /x on"), Ok(Some(Setting::WithRc)));
        for refused in ["--rc", "off --rc", "on --rc --rc", "on off", "rc"] {
            assert!(parse(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn unknown_arguments_and_http_sources_are_usage_errors() {
        for (args, want) in [
            (&["--force"][..], "Usage:"),
            (&["--from"][..], "Usage:"),
            (&["0.9.0"][..], "Usage:"),
            (
                &["--from", "http://127.0.0.1:9/release"][..],
                crate::mint_cli::HTTP_REFUSED,
            ),
        ] {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(run(&args, &mut out, &mut err), USAGE_ERROR, "{args:?}");
            assert!(String::from_utf8(err).unwrap().contains(want), "{args:?}");
            assert!(out.is_empty());
        }
    }
}
