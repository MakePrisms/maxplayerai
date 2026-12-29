//! `maxplayer update` for a binary that came from the `maxplayer` npm package.
//!
//! Where the running binary is says which install it belongs to. Only a global one
//! (`<prefix>/lib/node_modules/maxplayer`) is updated. A copy in a project's `node_modules` belongs to
//! that project's package.json, and npx, pnpm, yarn, bun and Volta keep their own records.
//!
//! npm installs the new release into a staging prefix next to the installed package. The new binary
//! must report the release's version there; then the package directory is swapped by rename. So an npm
//! that fails or is stopped halfway leaves the installed package as it was, which `npm install -g`
//! over it does not promise: npm moves the old package away before it unpacks the new one.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::mint_cli::{probe_version, shell_quote};

/// npm retries on its own; this only ends one that never finishes.
const NPM_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Older than any npm that can still be running.
const STALE_STAGE_AGE: Duration = Duration::from_secs(60 * 60);
const STAGE_PREFIX: &str = ".maxplayer-update-";
/// `node_modules/@maxplayerai/<platform>/bin/maxplayer` in the package.
const PAYLOAD_DEPTH: usize = 5;

#[derive(Debug, PartialEq)]
pub(crate) enum NpmInstall {
    Global(Global),
    /// Not ours to change: who installed it and how to update it.
    Other(String),
}

#[derive(Debug, PartialEq)]
pub(crate) struct Global {
    prefix: PathBuf,
    /// `<prefix>/lib/node_modules/maxplayer`.
    package: PathBuf,
    /// The binary's path inside `package`.
    payload: PathBuf,
}

/// The npm install the binary at `target` (symlinks resolved) belongs to, `None` when it is not in a
/// `node_modules`.
pub(crate) fn find(target: &Path) -> Option<NpmInstall> {
    let project = target
        .ancestors()
        .filter(|dir| dir.ends_with("node_modules"))
        .last()?
        .parent()?;
    let path = target.to_string_lossy();
    if path.contains("/_npx/") {
        return Some(NpmInstall::Other(
            "npx runs it from its cache: start it with `npx maxplayer@latest`".to_owned(),
        ));
    }
    for (dir, tool) in [
        ("/.pnpm/", "pnpm"),
        ("/pnpm/global/", "pnpm"),
        ("/yarn/global/", "yarn"),
        ("/.bun/install/", "bun"),
        ("/.volta/", "Volta"),
    ] {
        if path.contains(dir) {
            return Some(NpmInstall::Other(format!(
                "{tool} installed it: update it with {tool}"
            )));
        }
    }
    Some(match global(target) {
        Some(global) => NpmInstall::Global(global),
        None => NpmInstall::Other(format!(
            "it belongs to the project in {}: update it there, with npm for example with \
             `npm install maxplayer@latest`",
            project.display()
        )),
    })
}

fn global(target: &Path) -> Option<Global> {
    let package = target.ancestors().nth(PAYLOAD_DEPTH)?;
    let payload = target.strip_prefix(package).ok()?;
    let prefix = package.ancestors().nth(3)?;
    (package.ends_with("lib/node_modules/maxplayer")
        && payload.starts_with("node_modules/@maxplayerai")
        // A project in a directory named `lib`.
        && !prefix.join("lib/package.json").exists())
    .then(|| Global {
        prefix: prefix.to_owned(),
        package: package.to_owned(),
        payload: payload.to_owned(),
    })
}

impl Global {
    /// The directories the swap writes to.
    pub(crate) fn dirs(&self) -> [&Path; 2] {
        [self.modules(), &self.package]
    }

    fn modules(&self) -> &Path {
        self.package.parent().unwrap_or(&self.prefix)
    }

    /// The same update by hand.
    fn command(&self, version: &str) -> String {
        format!(
            "npm install -g --prefix {} maxplayer@{version}",
            shell_quote(&self.prefix)
        )
    }

    /// Replace the package with release `version`. `is_release` judges the new binary's version line,
    /// which is returned; `still_wanted` is asked right before the swap.
    pub(crate) fn install(
        &self,
        version: &str,
        is_release: impl Fn(&str) -> bool,
        still_wanted: &dyn Fn() -> Result<(), String>,
    ) -> Result<String, String> {
        self.remove_stale_stages();
        // The time too: in a container, the process after a restart often has the same pid.
        let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_millis();
        let stage = Stage(
            self.modules()
                .join(format!("{STAGE_PREFIX}{}-{now}", std::process::id())),
        );
        fs::create_dir(&stage.0)
            .map_err(|e| format!("could not create {}: {e}", stage.0.display()))?;
        let by_hand = |why: String| {
            format!(
                "{why}. Nothing was changed. By hand: `{}`",
                self.command(version)
            )
        };
        self.npm_install(&stage.0, version).map_err(by_hand)?;

        let new = stage.0.join("lib/node_modules/maxplayer");
        let line = probe_version(&new.join(&self.payload)).map_err(by_hand)?;
        if !is_release(&line) {
            return Err(by_hand(format!(
                "the maxplayer@{version} that npm installed reports {line:?}, not that release"
            )));
        }
        // The swap does not touch `<prefix>/bin`, where npm linked the commands of the old package.
        if commands(&new) != commands(&self.package) {
            return Err(by_hand(format!(
                "maxplayer@{version} installs other commands than this version"
            )));
        }
        // One swap at a time, also between homes that share this install: the second one then sees in
        // `still_wanted` that the binary changed.
        let modules = fs::File::open(self.modules());
        let _lock = modules.and_then(|dir| dir.lock().map(|()| dir));
        still_wanted()?;
        swap(&self.package, &new, &stage.0.join("old"))
            .map_err(|e| format!("could not replace {}: {e}", self.package.display()))?;
        Ok(line)
    }

    fn npm_install(&self, stage: &Path, version: &str) -> Result<(), String> {
        let log = stage.join("npm.log");
        let stderr = fs::File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
        // Node itself is often installed in the same prefix, and a service's PATH may not have it.
        let mut path = OsString::from(self.prefix.join("bin"));
        if let Some(rest) = std::env::var_os("PATH") {
            path.push(":");
            path.push(rest);
        }
        let mut npm = Command::new("npm")
            .args(["install", "--global", "--prefix"])
            .arg(stage)
            // The binary is an optional dependency, which a user's config can leave out.
            .args(["--include=optional", "--no-audit", "--no-fund"])
            .args(["--no-update-notifier", "--loglevel=error"])
            .arg(format!("maxplayer@{version}"))
            .env("PATH", path)
            .current_dir(&self.prefix)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .map_err(|e| format!("could not run npm: {e}"))?;
        let deadline = Instant::now() + NPM_TIMEOUT;
        let status = loop {
            match npm.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                other => {
                    let _ = npm.kill();
                    let _ = npm.wait();
                    return Err(match other {
                        Err(e) => format!("waiting for npm: {e}"),
                        Ok(_) => "npm did not finish".to_owned(),
                    });
                }
            }
        };
        if status.success() {
            return Ok(());
        }
        let log = fs::read_to_string(&log).unwrap_or_default();
        Err(format!(
            "npm could not install maxplayer@{version} ({status}): {}",
            npm_error(&log)
        ))
    }

    /// Stages of an update that was killed. Best effort.
    fn remove_stale_stages(&self) {
        for entry in fs::read_dir(self.modules()).into_iter().flatten().flatten() {
            let ours = entry
                .file_name()
                .to_string_lossy()
                .starts_with(STAGE_PREFIX);
            let old = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|at| at.elapsed().ok())
                .is_some_and(|age| age > STALE_STAGE_AGE);
            if ours && old {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
}

struct Stage(PathBuf);

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Put `new` where `package` is; `old` is a free name on the same filesystem. When it fails, the
/// package that was there is back in place.
fn swap(package: &Path, new: &Path, old: &Path) -> io::Result<()> {
    match fs::rename(package, old) {
        Ok(()) => fs::rename(new, package).inspect_err(|_| {
            let _ = fs::rename(old, package);
        }),
        // In a container, a directory that comes from the image cannot be renamed (overlayfs), but it
        // can be removed. The new one is complete and verified by now.
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            fs::remove_dir_all(package)?;
            fs::rename(new, package)
        }
        Err(e) => Err(e),
    }
}

/// `bin` in the package's package.json.
fn commands(package: &Path) -> Option<serde_json::Value> {
    let json = fs::read(package.join("package.json")).ok()?;
    let mut json: serde_json::Value = serde_json::from_slice(&json).ok()?;
    json.get_mut("bin").map(serde_json::Value::take)
}

/// The lines of npm's error output that say what is wrong, on one line.
fn npm_error(log: &str) -> String {
    let lines: Vec<&str> = log
        .lines()
        .map(|line| line.trim_start_matches("npm error").trim())
        .filter(|line| !line.is_empty() && !line.starts_with("A complete log"))
        .take(3)
        .collect();
    if lines.is_empty() {
        "it printed no error".to_owned()
    } else {
        lines.join("; ").trim_end_matches('.').to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_global_npm_install_is_updated() {
        let payload = "node_modules/@maxplayerai/linux-x64/bin/maxplayer";
        for prefix in ["/usr/local", "/home/a/.nvm/versions/node/v24.1.0"] {
            let package = format!("{prefix}/lib/node_modules/maxplayer");
            assert_eq!(
                find(Path::new(&format!("{package}/{payload}"))),
                Some(NpmInstall::Global(Global {
                    prefix: prefix.into(),
                    package: package.into(),
                    payload: payload.into(),
                }))
            );
        }
        for (path, how) in [
            ("/home/a/app", "the project in /home/a/app:"),
            ("/home/a/lib", "the project in /home/a/lib:"),
            (
                "/home/a/app/node_modules/maxplayer",
                "the project in /home/a/app:",
            ),
            ("/home/a/.npm/_npx/5f1c", "npx maxplayer@latest"),
            (
                "/home/a/app/node_modules/.pnpm/@maxplayerai+linux-x64@0.9.0",
                "with pnpm",
            ),
            ("/home/a/.config/yarn/global", "with yarn"),
            ("/home/a/.bun/install/global", "with bun"),
            (
                "/home/a/.volta/tools/image/packages/maxplayer/lib/node_modules/maxplayer",
                "with Volta",
            ),
        ] {
            let found = find(Path::new(&format!("{path}/{payload}")));
            let Some(NpmInstall::Other(text)) = &found else {
                panic!("{path}: {found:?}");
            };
            assert!(text.contains(how), "{path}: {text}");
        }
        assert_eq!(find(Path::new("/home/a/.local/bin/maxplayer")), None);
    }

    #[test]
    fn a_failed_swap_puts_the_old_package_back() {
        let tmp = tempfile::tempdir().unwrap();
        let at = |name: &str| tmp.path().join(name);
        fs::create_dir(at("package")).unwrap();
        fs::write(at("package/old-file"), "").unwrap();
        assert!(swap(&at("package"), &at("absent"), &at("old")).is_err());
        assert!(at("package/old-file").exists());
    }

    /// An overlayfs refuses the first rename in the same way as another filesystem does.
    #[test]
    fn a_package_that_cannot_be_renamed_away_is_still_replaced() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let Ok(other) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        let dev = |dir: &tempfile::TempDir| fs::metadata(dir.path()).unwrap().dev();
        if dev(&tmp) == dev(&other) {
            return;
        }
        let at = |name: &str| tmp.path().join(name);
        fs::create_dir(at("package")).unwrap();
        fs::write(at("package/old-file"), "").unwrap();
        fs::create_dir(at("new")).unwrap();
        fs::write(at("new/new-file"), "").unwrap();
        swap(&at("package"), &at("new"), &other.path().join("old")).unwrap();
        assert!(at("package/new-file").exists() && !at("package/old-file").exists());
    }

    #[test]
    fn the_npm_error_is_one_line_without_the_log_path() {
        let log = "npm error code ETARGET\nnpm error notarget No matching version found for \
                   maxplayer@99.0.0.\nnpm error A complete log of this run can be found in: /x\n";
        assert_eq!(
            npm_error(log),
            "code ETARGET; notarget No matching version found for maxplayer@99.0.0"
        );
        assert_eq!(npm_error(""), "it printed no error");
    }
}
