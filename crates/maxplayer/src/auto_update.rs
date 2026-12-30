//! Opt-in automatic updates (`auto_update` in config.toml, issue #383): a newer stable release, or
//! with `auto_update_rc` also a newer release candidate, is installed over this binary, with the code
//! behind `maxplayer update`. Like that command it restarts nothing: a daemon keeps the version it was
//! started with until the user restarts it.
//!
//! Two things check for a release:
//! - a thread in each daemon: the buyer, the seller and `team watch` ([`start`]);
//! - `team inbox` and `team send`, on the command line and over MCP, for a home that runs no daemon.
//!   They start a process that outlives them and never wait for it ([`check_in_background`]).
//!
//! The setting is read again before every check, so turning it off needs no restart. A release is
//! trusted the way `maxplayer update` trusts it: HTTPS to GitHub and the release's own SHA256SUMS, or
//! the npm registry for a global npm install.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use maxplayer_core::home::{self, MaxplayerConfig, MaxplayerHome};
use maxplayer_core::opline;

use crate::mint_cli::{
    Latest, Source, VERSION, fingerprint, installed_exe, is_newer, is_prerelease, latest_release,
    latest_release_or_rc, mint_is_older_than, probe_version,
};

const SUCCESS: i32 = 0;
const RUNTIME_ERROR: i32 = 2;

/// How often the daemon looks for a release.
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// How often it looks at the setting, and how long after its start it first does either: a daemon
/// that is restarted over and over does not ask GitHub every time.
const LOOK_EVERY: Duration = Duration::from_secs(5 * 60);
/// How long a command leaves an unfinished background check alone before it starts another: a
/// sandbox or a scheduler can end that process together with the command.
const RETRY_EVERY: Duration = Duration::from_secs(30 * 60);

/// INTERNAL: the process [`check_in_background`] starts, `maxplayer __auto-update`.
pub(crate) const BACKGROUND_ARG: &str = "__auto-update";

/// Seconds between checks (and before the first), for tests.
const POLL_ENV: &str = "MAXPLAYER_AUTO_UPDATE_POLL_SECS";
/// The release directory to download from, as `maxplayer update --from`.
const FROM_ENV: &str = "MAXPLAYER_AUTO_UPDATE_FROM";

/// The last check, for `maxplayer update auto`: a daemon started by a client has no visible log.
const STATE_FILE: &str = "auto-update.json";
/// Held during a check, so a home's buyer and seller do not both download the same release.
const LOCK_FILE: &str = "auto-update.lock";

/// What `maxplayer update auto` sets and shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Setting {
    Off,
    /// Stable releases only.
    Stable,
    /// Stable releases and release candidates.
    WithRc,
}

impl Setting {
    pub(crate) fn of(config: &MaxplayerConfig) -> Self {
        match (config.auto_update, config.auto_update_rc) {
            (false, _) => Self::Off,
            (true, false) => Self::Stable,
            (true, true) => Self::WithRc,
        }
    }

    /// The releases it installs.
    pub(crate) fn releases(self) -> &'static str {
        match self {
            Self::WithRc => "stable releases and release candidates",
            Self::Off | Self::Stable => "stable releases",
        }
    }
}

/// Why this configuration cannot be updated automatically: the `maxplayer` in an image the user
/// chose stays as it is, and a newer one on the host may not work with it. The updater refuses it too,
/// because `--skip-doctor` or a later config change gets past doctor.
pub(crate) fn conflict(config: &MaxplayerConfig) -> Option<String> {
    let image = config.sandbox.as_ref()?.custom_image()?;
    Some(format!(
        "[sandbox] image = {image:?} is a custom image, and the maxplayer inside it is not updated \
         with this one"
    ))
}

const CONFLICT_FIX: &str = "run `maxplayer update auto off` and update maxplayer and the image together, or remove `image` \
     from [sandbox] to use the image that matches each release";

/// Why automatic updates cannot work for this home or this install, and what to do. Nobody should
/// believe that they are on when they are not, so `doctor` fails on this (which stops `seller serve`)
/// and `update auto on` refuses it.
pub(crate) fn unusable(config: &MaxplayerConfig) -> Option<(String, &'static str)> {
    if let Some(why) = conflict(config) {
        return Some((why, CONFLICT_FIX));
    }
    let how = match installed_exe() {
        Ok(target) => crate::update_cli::not_updatable(&target)?,
        Err(error) => format!("could not find the file this maxplayer runs from: {error}"),
    };
    Some((
        format!("this install does not update itself: {how}"),
        "run `maxplayer update auto off`, or use an install that updates itself (install.sh, or \
         `npm install -g maxplayer`)",
    ))
}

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
                    let message = check(&home, target, &daemon_note());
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

/// The setting again, after a download or a wait for the lock: the user may have changed it. `rc`:
/// what would be installed is a release candidate.
fn still_wanted(home: &MaxplayerHome, rc: bool) -> Result<(), String> {
    let mut home = home.clone();
    home::reload_config(&mut home).map_err(|error| format!("not installed: {error}"))?;
    if !home.config.auto_update {
        return Err("not installed: automatic updates were turned off".to_owned());
    }
    if rc && !home.config.auto_update_rc {
        return Err("not installed: release candidates were turned off".to_owned());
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

/// One check: install the latest release that `home`'s setting allows at `target` if the file there is
/// older. Returns what happened, for the log and `maxplayer update auto`; `restart` says there who runs
/// it when.
fn check(home: &MaxplayerHome, target: &Path, restart: &str) -> String {
    let before = fingerprint(target);
    let with_rc = home.config.auto_update_rc;
    let latest = if with_rc {
        latest_release_or_rc()
    } else {
        latest_release(false)
    };
    let Latest::Found(version) = &latest else {
        return format!("latest release: {}; nothing was changed", latest.describe());
    };
    let is_rc = is_prerelease(version);
    if is_rc && !with_rc {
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
            format!("maxplayer {installed} is installed. {restart}")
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
        &|| still_wanted(home, is_rc),
        &mut std::io::sink(),
    ) {
        Ok((_, warnings)) => {
            let mut message = format!(
                "installed maxplayer {version} at {} (it was {installed}). {restart} Release notes: {}",
                target.display(),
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

fn daemon_note() -> String {
    format!("This daemon keeps running {VERSION} until you restart it.")
}

const COMMAND_NOTE: &str =
    "The next maxplayer command runs it; a daemon that is already running needs a restart.";

/// For a command that must not wait: when automatic updates are on for the home at `root` and no
/// check was made in the last [`CHECK_EVERY`], start one in a process of its own. Otherwise this only
/// reads two small files. Best effort and silent: a problem here is not the command's.
pub(crate) fn check_in_background(root: &Path) {
    let _ = try_check_in_background(root);
}

fn try_check_in_background(root: &Path) -> Option<()> {
    let (_, check_every) = periods(std::env::var(POLL_ENV).ok().as_deref());
    if !State::load(root).is_due(now(), check_every) {
        return None;
    }
    let config = home::bootstrap(root).ok()?.config;
    if !config.auto_update || conflict(&config).is_some() {
        return None;
    }
    let exe = installed_exe().ok()?;
    // Held: a check runs now, or another command is starting one. Never waited for.
    let lock = std::fs::File::create(root.join(LOCK_FILE)).ok()?;
    lock.try_lock().ok()?;
    let mut state = State::load(root);
    if !state.is_due(now(), check_every) {
        return None;
    }
    // Written first: if it cannot be, every command would start a process.
    state.started_at = Some(now());
    state.save(root).ok()?;
    let mut command = Command::new(exe);
    command
        .arg(BACKGROUND_ARG)
        .env("MAXPLAYER_HOME", root)
        // None of the command's own pipes: whoever reads its output waits until they are closed.
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Its own process group, like the buyer daemon: a Ctrl-C at the command does not reach it.
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.spawn().ok()?;
    // For `maxplayer mcp`, which lives on: an unwaited child stays a zombie.
    std::thread::spawn(move || child.wait());
    Some(())
}

/// `maxplayer __auto-update`: the check [`check_in_background`] announced. The result is in
/// [`STATE_FILE`]; nobody reads this process's output or exit code.
pub(crate) fn background_check() -> i32 {
    let _ = try_background_check();
    SUCCESS
}

fn try_background_check() -> Option<()> {
    let target = installed_exe().ok()?;
    let root = home::default_home_dir().ok()?;
    let _lock = lock(&root);
    // A daemon finished a check while this process waited for the lock.
    State::load(&root).started_at?;
    // Read after that wait: the user may have changed the setting.
    let home = home::bootstrap(&root).ok()?;
    let message = match still_wanted(&home, false) {
        Ok(()) => check(&home, &target, COMMAND_NOTE),
        Err(why) => why,
    };
    record(&home.root, &message);
    Some(())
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

/// [`STATE_FILE`]. Unreadable reads as empty: a check is due.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct State {
    /// The last finished check and what happened.
    #[serde(default)]
    checked_at: Option<u64>,
    #[serde(default)]
    result: String,
    /// A background check that was started and has not finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_at: Option<u64>,
}

impl State {
    fn load(root: &Path) -> Self {
        std::fs::read(root.join(STATE_FILE))
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok())
            .unwrap_or_default()
    }

    fn save(&self, root: &Path) -> std::io::Result<()> {
        std::fs::write(root.join(STATE_FILE), serde_json::to_string(self)?)
    }

    /// Whether a command starts a check at `now`. A time in the future (the clock was set back) does
    /// not count.
    fn is_due(&self, now: u64, check_every: Duration) -> bool {
        let within = |at: Option<u64>, period: Duration| {
            at.and_then(|at| now.checked_sub(at))
                .is_some_and(|age| age < period.as_secs())
        };
        !within(self.checked_at, check_every)
            && !within(self.started_at, RETRY_EVERY.min(check_every))
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn record(root: &Path, result: &str) {
    let state = State {
        checked_at: Some(now()),
        result: result.to_owned(),
        started_at: None,
    };
    if let Err(error) = state.save(root) {
        opline!("auto update: {STATE_FILE} not written ({error})");
    }
}

/// `maxplayer update auto [on [--rc]|off] [--home <dir>]`: `Some` sets, `None` prints.
pub(crate) fn command(
    set: Option<Setting>,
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
    set: Option<Setting>,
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
    if set.is_some_and(|wanted| wanted != Setting::Off)
        && let Some((why, _)) = unusable(&home.config)
    {
        return Err(format!("automatic updates were not turned on: {why}."));
    }
    if let Some(wanted) = set {
        home::save_config(&mut home, |config| {
            config.auto_update = wanted != Setting::Off;
            config.auto_update_rc = wanted == Setting::WithRc;
        })
        .map_err(|e| e.to_string())?;
    }
    let setting = Setting::of(&home.config);
    let on = setting != Setting::Off;
    let shown = match setting {
        Setting::Off => "off",
        Setting::Stable => "on",
        Setting::WithRc => "on, with release candidates",
    };
    let _ = writeln!(out, "automatic updates: {shown}");
    if set.is_some_and(|wanted| wanted != setting) {
        let _ = writeln!(
            out,
            "MAXPLAYER_AUTO_UPDATE or MAXPLAYER_AUTO_UPDATE_RC is set in this environment and wins \
             over config.toml."
        );
    }
    if on {
        if let Some((why, fix)) = unusable(&home.config) {
            let _ = writeln!(out, "They cannot work here: {why}; {fix}.");
        }
        if set.is_some() {
            let _ = writeln!(
                out,
                "Newer {} are installed over this one: a global npm install through npm, \
                 any other checked against the release's SHA256SUMS (releases are not signed yet). A \
                 running buyer daemon, seller \
                 daemon or `maxplayer team watch` checks every 6 hours. Without one, `maxplayer team \
                 inbox` and `team send` start the check in the background. Nothing is restarted: a \
                 daemon runs the new version after its next restart. Restart a daemon that an older \
                 maxplayer started, so that it reads this setting.",
                setting.releases()
            );
        }
    }
    if set.is_none() {
        let state = State::load(&root);
        let minutes = |at: u64| now().saturating_sub(at) / 60;
        if let Some(at) = state.checked_at {
            let _ = writeln!(
                out,
                "last check ({} min ago): {}",
                minutes(at),
                state.result
            );
        }
        if on && let Some(at) = state.started_at {
            // `maxplayer update` installs stable releases only.
            let now = match setting {
                Setting::WithRc => "",
                _ => "; `maxplayer update` installs the release now",
            };
            let _ = writeln!(
                out,
                "A background check started {} min ago has not finished. If something stopped it, a \
                 later `maxplayer team inbox` or `team send` starts it again{now}.",
                minutes(at)
            );
        }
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
    fn a_command_starts_a_check_only_when_one_is_due() {
        let due = |checked_at, started_at| {
            let state = State {
                checked_at,
                started_at,
                ..State::default()
            };
            state.is_due(1_000_000, CHECK_EVERY)
        };
        let ago = |secs: u64| Some(1_000_000 - secs);
        assert!(due(None, None));
        assert!(!due(ago(0), None) && !due(ago(21599), None));
        assert!(due(ago(21600), None));
        // Started and not finished: tried again sooner.
        assert!(!due(None, ago(0)) && !due(ago(21600), ago(1799)));
        assert!(due(None, ago(1800)) && due(ago(21600), ago(1800)));
        assert!(!due(ago(60), ago(1800)));
        // The clock was set back.
        assert!(due(Some(1_000_001), None) && due(None, Some(1_000_001)));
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
