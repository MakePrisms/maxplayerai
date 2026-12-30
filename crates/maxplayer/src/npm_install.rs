//! `maxplayer update` for a binary that came from the `maxplayer` npm package.
//!
//! Where the running binary is says which install it belongs to. Only a global one
//! (`<prefix>/lib/node_modules/maxplayer`) is updated. A copy in a project's `node_modules` belongs to
//! that project's package.json, and npx, pnpm, yarn, bun and Volta keep their own records.
//!
//! npm does the update: `npm install -g`. The package's postinstall script fails when the binary for
//! this machine is missing or is another version, and npm then puts the installed version back. The
//! download goes to npm's cache first, because npm moves the installed package away before it fetches
//! the new one: without that, there is no `maxplayer` for as long as the download takes, and an npm
//! that is killed in that time leaves none.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::mint_cli::shell_quote;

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
    /// The package that holds the binary: `@maxplayerai/<platform>`.
    platform: String,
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
    let platform = target
        .strip_prefix(package.join("node_modules"))
        .ok()?
        .ancestors()
        .nth(2)?
        .to_str()?;
    let prefix = package.ancestors().nth(3)?;
    (package.ends_with("lib/node_modules/maxplayer")
        && platform.starts_with("@maxplayerai/")
        // A project in a directory named `lib`.
        && !prefix.join("lib/package.json").exists())
    .then(|| Global {
        prefix: prefix.to_owned(),
        package: package.to_owned(),
        platform: platform.to_owned(),
    })
}

impl Global {
    /// The directories npm writes to.
    pub(crate) fn dirs(&self) -> Vec<PathBuf> {
        vec![
            self.prefix.join("lib/node_modules"),
            self.package.clone(),
            self.prefix.join("bin"),
        ]
    }

    /// Install release `version` over the package. `still_wanted` is asked after the download, right
    /// before npm replaces anything.
    pub(crate) fn install(
        &self,
        version: &str,
        still_wanted: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        let package = format!("maxplayer@{version}");
        let npm = |args: &[&str]| {
            self.npm(args).map_err(|why| {
                format!(
                    "npm could not install {package}: {why}. The installed version was kept. By hand: \
                     `npm install -g --prefix {} {package}`",
                    shell_quote(&self.prefix)
                )
            })
        };
        let binary = format!("{}@{version}", self.platform);
        npm(&["cache", "add", &package, &binary])?;
        // One npm at a time, also between homes that share this install: the second one then sees in
        // `still_wanted` that the binary changed.
        let modules = fs::File::open(self.prefix.join("lib/node_modules"));
        let _lock = modules.and_then(|dir| dir.lock().map(|()| dir));
        still_wanted()?;
        // The binary is an optional dependency, which a user's config can leave out.
        npm(&["install", "--global", "--include=optional", &package])
    }

    fn npm(&self, args: &[&str]) -> Result<(), String> {
        // Node itself is often installed in the same prefix, and a service's PATH may not have it.
        let mut path = OsString::from(self.prefix.join("bin"));
        if let Some(rest) = std::env::var_os("PATH") {
            path.push(":");
            path.push(rest);
        }
        let output = Command::new("npm")
            .args(args)
            .arg("--prefix")
            .arg(&self.prefix)
            .args(["--no-audit", "--no-fund"])
            .args(["--no-update-notifier", "--loglevel=error"])
            .env("PATH", path)
            .current_dir(&self.prefix)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("could not run npm: {e}"))?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "{} ({})",
            npm_error(&String::from_utf8_lossy(&output.stderr)),
            output.status
        ))
    }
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
                    platform: "@maxplayerai/linux-x64".into(),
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
