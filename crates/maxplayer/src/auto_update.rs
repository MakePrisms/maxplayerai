//! Opt-in automatic updates (`auto_update` in config.toml, issue #383): a running buyer or seller
//! daemon installs a newer stable release over its own binary, with the code behind `maxplayer
//! update`. Like that command it restarts nothing: the daemon keeps the version it was started with
//! until the user restarts it.
//!
//! The setting is read again before every check, so turning it off needs no restart. A release is
//! trusted the way `maxplayer update` trusts it: HTTPS to GitHub and the release's own SHA256SUMS.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use maxplayer_core::home::{self, MaxplayerConfig, MaxplayerHome};
use maxplayer_core::opline;

use crate::mint_cli::{
    Latest, Source, VERSION, fingerprint, installed_exe, is_newer, is_prerelease, latest_release,
    mint_is_older_than, probe_version,
};

const SUCCESS: i32 = 0;
const RUNTIME_ERROR: i32 = 2;

/// How often the daemon looks for a release.
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// How often it looks at the setting, and how long after its start it first does either: a daemon
/// that is restarted over and over does not ask GitHub every time.
const LOOK_EVERY: Duration = Duration::from_secs(5 * 60);

/// Seconds between checks (and before the first), for tests.
const POLL_ENV: &str = "MAXPLAYER_AUTO_UPDATE_POLL_SECS";
/// The release directory to download from, as `maxplayer update --from`.
const FROM_ENV: &str = "MAXPLAYER_AUTO_UPDATE_FROM";

/// The last check, for `maxplayer update auto`: a daemon started by a client has no visible log.
const STATE_FILE: &str = "auto-update.json";
/// Held during a check, so a home's buyer and seller do not both download the same release.
const LOCK_FILE: &str = "auto-update.lock";

/// Why this configuration cannot be updated automatically: the `maxplayer` in an image the user
/// chose stays as it is, and a newer one on the host may not work with it. `doctor` fails on this
/// (which stops `seller serve`), and the updater refuses it too, because `--skip-doctor` or a later
/// config change gets past doctor.
pub(crate) fn conflict(config: &MaxplayerConfig) -> Option<String> {
    let image = config.sandbox.as_ref()?.custom_image()?;
    Some(format!(
        "[sandbox] image = {image:?} is a custom image, and the maxplayer inside it is not updated \
         with this one"
    ))
}

pub(crate) const CONFLICT_FIX: &str = "run `maxplayer update auto off` and update maxplayer and the image together, or remove `image` \
     from [sandbox] to use the image that matches each release";

/// Start the updater of a daemon that serves `home`. It runs whether or not the setting is on, so
/// turning it on needs no restart either.
pub(crate) fn start(home: &MaxplayerHome) {
    // Resolved now: once the file is replaced, Linux no longer names it for this process.
    let target = match installed_exe() {
        Ok(target) => target,
        Err(error) => {
            if home.config.auto_update {
                opline!("auto update not started: could not find this maxplayer's file: {error}");
            }
            return;
        }
    };
    let home = home.clone();
    let spawned = std::thread::Builder::new()
        .name("maxplayer-auto-update".to_owned())
        .spawn(move || run(home, &target));
    if let Err(error) = spawned {
        opline!("auto update not started: {error}");
    }
}

fn run(mut home: MaxplayerHome, target: &Path) {
    let (look_every, check_every) = periods(std::env::var(POLL_ENV).ok().as_deref());
    let mut last_check: Option<Instant> = None;
    let mut last_message = String::new();
    loop {
        std::thread::sleep(look_every);
        if last_check.is_some_and(|at| at.elapsed() < check_every) {
            continue;
        }
        // An unreadable config is no permission to install anything.
        let message = match home::reload_config(&mut home) {
            Err(error) => format!("not checked: {error}"),
            Ok(()) if !home.config.auto_update => {
                last_message.clear();
                continue;
            }
            Ok(()) => match conflict(&home.config) {
                Some(why) => format!("refused: {why}; {CONFLICT_FIX}"),
                None => {
                    last_check = Some(Instant::now());
                    let _lock = lock(&home.root);
                    let message = check(target, &|| still_wanted(&home));
                    record(&home.root, &message);
                    message
                }
            },
        };
        if message != last_message {
            opline!("auto update: {message}");
            last_message = message;
        }
    }
}

/// The setting again, after a download or a wait for the lock: the user may have changed it.
fn still_wanted(home: &MaxplayerHome) -> Result<(), String> {
    let mut home = home.clone();
    home::reload_config(&mut home).map_err(|error| format!("not installed: {error}"))?;
    if !home.config.auto_update {
        return Err("not installed: automatic updates were turned off".to_owned());
    }
    match conflict(&home.config) {
        Some(why) => Err(format!("not installed: {why}; {CONFLICT_FIX}")),
        None => Ok(()),
    }
}

fn periods(poll_secs: Option<&str>) -> (Duration, Duration) {
    match poll_secs.and_then(|secs| secs.parse().ok()) {
        Some(secs) if secs > 0 => (Duration::from_secs(secs), Duration::from_secs(secs)),
        _ => (LOOK_EVERY, CHECK_EVERY),
    }
}

/// Waits for another daemon's check to finish. Best effort: without the lock both download, and
/// only the first one replaces the file.
fn lock(root: &Path) -> Option<std::fs::File> {
    let file = std::fs::File::create(root.join(LOCK_FILE)).ok()?;
    file.lock().ok()?;
    Some(file)
}

/// One check: install the latest stable release at `target` if the file there is older. Returns what
/// happened, for the log and `maxplayer update auto`.
fn check(target: &Path, still_wanted: &dyn Fn() -> Result<(), String>) -> String {
    let before = fingerprint(target);
    let latest = latest_release(false);
    let Latest::Found(version) = &latest else {
        return format!("latest release: {}; nothing was changed", latest.describe());
    };
    if is_prerelease(version) {
        return format!("maxplayer {version} is a pre-release; nothing was changed");
    }
    // What is installed, not what runs: after an update this daemon is still the old version.
    let installed = match installed_version(target) {
        Ok(installed) => installed,
        Err(why) => return format!("{why}; nothing was changed"),
    };
    if !is_newer(version, &installed) {
        return if installed == VERSION {
            format!("maxplayer {installed} is up to date (latest release: {version})")
        } else {
            format!("maxplayer {installed} is installed. {}", restart_line())
        };
    }
    let from = match std::env::var(FROM_ENV) {
        Ok(url) if !url.trim().is_empty() => match Source::parse(&url) {
            Ok(source) => Some(source),
            Err(why) => return format!("{why}; nothing was changed"),
        },
        _ => None,
    };
    match crate::update_cli::install_release(
        target,
        before,
        version,
        &installed,
        from,
        still_wanted,
        &mut std::io::sink(),
    ) {
        Ok((_, warnings)) => {
            let mut message = format!(
                "installed maxplayer {version} at {} (it was {installed}). {} Release notes: {}",
                target.display(),
                restart_line(),
                crate::update_cli::release_notes_url(version)
            );
            for warning in warnings {
                message.push_str(&format!(" Warning: {warning}."));
            }
            if mint_is_older_than(version) {
                message.push(' ');
                message.push_str(crate::update_cli::MINT_REMINDER);
            }
            message
        }
        Err(why) => why,
    }
}

fn restart_line() -> String {
    format!("This daemon keeps running {VERSION} until you restart it.")
}

/// The version the file at `target` reports, a release or not.
fn installed_version(target: &Path) -> Result<String, String> {
    let line = probe_version(target)?;
    line.strip_prefix("maxplayer ")
        .and_then(|rest| rest.split(' ').next())
        .filter(|version| semver::Version::parse(version).is_ok())
        .map(str::to_owned)
        .ok_or_else(|| {
            format!(
                "{} reports {line:?}, not a maxplayer version",
                target.display()
            )
        })
}

fn record(root: &Path, result: &str) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let state = serde_json::json!({ "checked_at": now, "result": result }).to_string();
    if let Err(error) = std::fs::write(root.join(STATE_FILE), state) {
        opline!("auto update: {STATE_FILE} not written ({error})");
    }
}

fn last_check(root: &Path) -> Option<(u64, String)> {
    let state = std::fs::read(root.join(STATE_FILE)).ok()?;
    let state: serde_json::Value = serde_json::from_slice(&state).ok()?;
    Some((
        state["checked_at"].as_u64()?,
        state["result"].as_str()?.to_owned(),
    ))
}

/// `maxplayer update auto [on|off] [--home <dir>]`: `Some` sets, `None` prints.
pub(crate) fn command(
    set: Option<bool>,
    explicit_home: Option<PathBuf>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match command_inner(set, explicit_home, out) {
        Ok(()) => SUCCESS,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            RUNTIME_ERROR
        }
    }
}

fn command_inner(
    set: Option<bool>,
    explicit_home: Option<PathBuf>,
    out: &mut dyn Write,
) -> Result<(), String> {
    let root = match explicit_home {
        Some(root) => root,
        None => home::default_home_dir().map_err(|e| e.to_string())?,
    };
    if !home::is_initialized(&root) {
        return Err(format!(
            "no maxplayer home with a key at {} (check --home or MAXPLAYER_HOME)",
            root.display()
        ));
    }
    let mut home = home::bootstrap(&root).map_err(|e| e.to_string())?;
    if set == Some(true)
        && let Some(why) = conflict(&home.config)
    {
        return Err(format!(
            "automatic updates were not turned on: {why}. Remove `image` from [sandbox] first, or \
             keep updating maxplayer and the image together."
        ));
    }
    if let Some(on) = set {
        home::save_config(&mut home, |config| config.auto_update = on)
            .map_err(|e| e.to_string())?;
    }
    let on = home.config.auto_update;
    let _ = writeln!(out, "automatic updates: {}", if on { "on" } else { "off" });
    if set.is_some_and(|wanted| wanted != on) {
        let _ = writeln!(
            out,
            "MAXPLAYER_AUTO_UPDATE is set in this environment and wins over config.toml."
        );
    }
    if on {
        if let Some(why) = conflict(&home.config) {
            let _ = writeln!(out, "Refused on this home: {why}; {CONFLICT_FIX}.");
        }
        if set.is_some() {
            let _ = writeln!(
                out,
                "While a buyer or seller daemon runs on this home, it installs newer stable \
                 releases over this binary, checked against the release's SHA256SUMS (releases are \
                 not signed yet). It restarts nothing: a daemon runs the new version after its next \
                 restart. Restart a daemon that an older maxplayer started, so that it reads this \
                 setting."
            );
        }
        if let Some(how) = installed_exe()
            .ok()
            .and_then(|exe| crate::update_cli::owned_by_another_tool(&exe))
        {
            let _ = writeln!(out, "This install is only told about new releases: {how}.");
        }
    }
    if set.is_none()
        && let Some((at, result)) = last_check(&root)
    {
        let ago = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |now| now.as_secs().saturating_sub(at));
        let _ = writeln!(out, "last check ({} min ago): {result}", ago / 60);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_test_period_replaces_both_and_nonsense_does_not() {
        let secs = |a, b| (Duration::from_secs(a), Duration::from_secs(b));
        assert_eq!(periods(Some("2")), secs(2, 2));
        for unset in [None, Some(""), Some("0"), Some("-1"), Some("x")] {
            assert_eq!(periods(unset), secs(300, 21600), "{unset:?}");
        }
    }

    #[test]
    fn only_a_custom_docker_image_conflicts() {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};
        let with = |mode, image: Option<&str>| MaxplayerConfig {
            sandbox: Some(SandboxConfig {
                mode,
                image: image.map(str::to_owned),
                ..SandboxConfig::default()
            }),
            ..MaxplayerConfig::default()
        };
        assert_eq!(conflict(&MaxplayerConfig::default()), None);
        assert_eq!(conflict(&with(SandboxMode::Docker, None)), None);
        assert_eq!(conflict(&with(SandboxMode::Launcher, Some("x:1"))), None);
        let why = conflict(&with(SandboxMode::Docker, Some("x:1"))).unwrap();
        assert!(why.contains("\"x:1\""), "{why}");
    }
}
