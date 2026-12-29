//! `maxplayer update` driven as the shipped binary, with no network: the installed binary is a hard
//! link to the one under test, and the "release" is a `file://` directory holding a `.tar.gz` with a
//! stand-in `maxplayer` and a `SHA256SUMS`, shaped like the GitHub release `install.sh` reads.
#![cfg(feature = "wallet")]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

#[path = "../src/test_exec.rs"]
mod test_exec;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const NEW: &str = "999.0.0";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn platform() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "linux-x64",
        ("linux", "aarch64") => "linux-arm64",
        ("macos", "aarch64") => "darwin-arm64",
        ("macos", "x86_64") => "darwin-x64",
        other => panic!("no release platform for {other:?}"),
    }
}

struct World {
    tmp: tempfile::TempDir,
    /// The installed `maxplayer`.
    exe: PathBuf,
}

impl World {
    fn new() -> Self {
        Self::installed_at("bin")
    }

    /// `maxplayer` installed as `<tmp>/<dir>/maxplayer`. The temporary directory is on the target
    /// dir's filesystem so the install can be a hard link: replacing it leaves the original alone,
    /// and no descriptor open for writing can make running it fail with ETXTBSY.
    fn installed_at(dir: &str) -> Self {
        let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let dir = tmp.path().join(dir);
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir(tmp.path().join("release")).unwrap();
        let exe = dir.join("maxplayer");
        fs::hard_link(env!("CARGO_BIN_EXE_maxplayer"), &exe).unwrap();
        let world = Self { tmp, exe };
        world.latest(&format!("v{NEW}"));
        world
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// What `releases/latest` answers.
    fn latest(&self, tag: &str) {
        let reply = format!("{{\"tag_name\":\"{tag}\",\"draft\":false}}");
        fs::write(self.path("latest.json"), reply).unwrap();
    }

    /// Publish a release whose `maxplayer` reports `line`, listed in SHA256SUMS with `digest` (the
    /// real one when `None`).
    fn publish(&self, line: &str, digest: Option<&str>) {
        let script = format!("#!/bin/sh\n[ \"$1\" = --version ] && echo '{line}'\n");
        let stem = format!("maxplayer-{NEW}-{}", platform());
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(gz);
        let mut header = tar::Header::new_gnu();
        header.set_size(script.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, format!("{stem}/maxplayer"), script.as_bytes())
            .unwrap();
        let archive = builder.into_inner().unwrap().finish().unwrap();
        let real = hex::encode(Sha256::digest(&archive));
        fs::write(self.path(&format!("release/{stem}.tar.gz")), archive).unwrap();
        let sums = format!("{}  {stem}.tar.gz\n", digest.unwrap_or(&real));
        fs::write(self.path("release/SHA256SUMS"), sums).unwrap();
    }

    fn publish_good(&self) {
        self.publish(&format!("maxplayer {NEW} ({COMMIT})"), None);
    }

    /// `<exe> <args>` with no inherited `MAXPLAYER_*` variable, an absent home and no mint on PATH.
    fn run(&self, exe: &Path, args: &[&str]) -> (i32, String, String) {
        let mut cmd = Command::new(exe);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("MAXPLAYER_") {
                cmd.env_remove(key);
            }
        }
        let latest = format!("file://{}", self.path("latest.json").display());
        let output = cmd
            .args(args)
            .env("MAXPLAYER_RELEASES_LATEST_URL", latest)
            .env("MAXPLAYER_HOME", self.path("home"))
            .env("HOME", self.tmp.path())
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .output()
            .expect("run maxplayer");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    }

    fn update(&self) -> (i32, String, String) {
        self.update_as(&self.exe)
    }

    fn update_as(&self, exe: &Path) -> (i32, String, String) {
        let from = format!("file://{}", self.path("release").display());
        self.run(exe, &["update", "--from", &from])
    }

    /// The installed file is still the binary under test, with nothing left next to it.
    fn assert_untouched(&self) {
        let ino = |path: &Path| fs::metadata(path).unwrap().ino();
        assert_eq!(
            ino(&self.exe),
            ino(Path::new(env!("CARGO_BIN_EXE_maxplayer")))
        );
        self.assert_no_leftovers();
    }

    fn assert_no_leftovers(&self) {
        let names: Vec<_> = fs::read_dir(self.exe.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["maxplayer"]);
        assert!(!self.path("home").exists(), "update created the home");
    }
}

#[test]
fn a_newer_release_replaces_the_binary_and_asks_for_a_restart() {
    let w = World::new();
    w.publish_good();
    let (code, out, err) = w.update();
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("Verified sha256"), "{out}");
    assert!(
        out.contains(&format!(
            "from maxplayer {VERSION} to maxplayer {NEW} ({COMMIT})."
        )),
        "{out}"
    );
    assert!(
        out.contains("Nothing was restarted") && out.contains(&format!("keeps {VERSION} until")),
        "{out}"
    );
    assert!(
        !out.contains("maxplayer-mint"),
        "no mint is installed: {out}"
    );
    let (_, version, _) = w.run(&w.exe, &["--version"]);
    assert_eq!(version.trim(), format!("maxplayer {NEW} ({COMMIT})"));
    let mode = fs::metadata(&w.exe).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    w.assert_no_leftovers();
}

/// The reminder is only for a mint that `maxplayer mint upgrade` would replace.
#[test]
fn only_an_older_mint_is_named_after_the_update() {
    for (line, named) in [
        (format!("maxplayer-mint 0.0.1 ({COMMIT} release)"), true),
        (format!("maxplayer-mint {VERSION} ({COMMIT} release)"), true),
        (format!("maxplayer-mint {NEW} ({COMMIT} release)"), false),
        (format!("maxplayer-mint {VERSION} ({COMMIT})"), false),
    ] {
        let w = World::new();
        w.publish_good();
        // `$HOME/.local/bin`, where `maxplayer mint install` puts it.
        let mint = w.path(".local/bin/maxplayer-mint");
        fs::create_dir_all(mint.parent().unwrap()).unwrap();
        test_exec::write_from_child(&mint, format!("#!/bin/sh\necho '{line}'\n"));
        fs::set_permissions(&mint, fs::Permissions::from_mode(0o755)).unwrap();
        let (code, out, err) = w.update();
        assert_eq!(code, 0, "{line}: {out}\n{err}");
        assert_eq!(
            out.contains("maxplayer mint upgrade"),
            named,
            "{line}: {out}"
        );
    }
}

/// A symlink on PATH must keep pointing at the updated file, not become a second copy.
#[test]
fn a_symlinked_binary_is_updated_where_it_really_is() {
    let w = World::new();
    w.publish_good();
    let link = w.path("maxplayer-link");
    symlink(&w.exe, &link).unwrap();
    let (code, out, err) = w.update_as(&link);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(fs::read_link(&link).unwrap(), w.exe);
    let (_, version, _) = w.run(&link, &["--version"]);
    assert!(version.contains(NEW), "{version}");
    w.assert_no_leftovers();
}

#[test]
fn a_download_that_does_not_match_the_release_is_refused() {
    let w = World::new();
    w.publish(
        &format!("maxplayer {NEW} ({COMMIT})"),
        Some(&"a".repeat(64)),
    );
    let (code, out, err) = w.update();
    assert_eq!(code, 2, "{out}\n{err}");
    assert!(err.contains("does not match the release"), "{err}");
    w.assert_untouched();
}

#[test]
fn a_binary_that_reports_another_version_is_refused() {
    for line in [
        format!("maxplayer {VERSION} ({COMMIT})"),
        format!("maxplayer {NEW} (unknown)"),
        format!("maxplayer-mint {NEW} ({COMMIT} release)"),
    ] {
        let w = World::new();
        w.publish(&line, None);
        let (code, out, err) = w.update();
        assert_eq!(code, 2, "{line}: {out}\n{err}");
        assert!(err.contains("nothing was installed"), "{line}: {err}");
        w.assert_untouched();
    }
}

/// The archive is a FIFO, so the download blocks until it is fed; meanwhile another file is put at
/// the target, as a second updater or `install.sh` would. It must not be overwritten.
#[test]
fn a_binary_replaced_during_the_download_is_left_alone() {
    let w = World::new();
    w.publish_good();
    let asset = w.path(&format!("release/maxplayer-{NEW}-{}.tar.gz", platform()));
    let archive = fs::read(&asset).unwrap();
    fs::remove_file(&asset).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&asset)
            .status()
            .unwrap()
            .success()
    );
    let feed = {
        let (exe, swap) = (w.exe.clone(), w.path("swap"));
        std::thread::spawn(move || {
            // Opening the FIFO for writing returns once the updater has it open for reading, which
            // is after it recorded what is installed.
            let mut fifo = fs::OpenOptions::new().write(true).open(asset).unwrap();
            fs::write(&swap, "someone else's maxplayer").unwrap();
            fs::rename(&swap, exe).unwrap();
            std::io::Write::write_all(&mut fifo, &archive).unwrap();
        })
    };
    let (code, out, err) = w.update();
    feed.join().unwrap();
    assert_eq!(code, 2, "{out}\n{err}");
    assert!(err.contains("changed while"), "{err}");
    assert_eq!(fs::read(&w.exe).unwrap(), b"someone else's maxplayer");
    w.assert_no_leftovers();
}

/// The release directory is empty here: nothing is downloaded when there is nothing to update.
#[test]
fn the_same_or_an_older_release_changes_nothing() {
    for tag in [format!("v{VERSION}"), "v0.0.1".to_owned()] {
        let w = World::new();
        w.latest(&tag);
        let (code, out, err) = w.update();
        assert_eq!(code, 0, "{tag}: {out}\n{err}");
        assert!(out.contains("Nothing to update"), "{tag}: {out}");
        w.assert_untouched();
    }
}

#[test]
fn a_failed_lookup_changes_nothing() {
    let w = World::new();
    fs::remove_file(w.path("latest.json")).unwrap();
    let (code, out, err) = w.update();
    assert_eq!(code, 2, "{out}\n{err}");
    assert!(err.contains("could not look up the latest"), "{err}");
    w.assert_untouched();
}

#[test]
fn an_npm_install_gets_the_npm_command_and_is_not_changed() {
    let w = World::installed_at("lib/node_modules/@maxplayer/cli/bin");
    w.publish_good();
    let (code, out, err) = w.update();
    assert_eq!(code, 2, "{out}\n{err}");
    assert!(err.contains("npm install -g maxplayer@latest"), "{err}");
    assert!(err.contains(NEW), "{err}");
    w.assert_untouched();
}

#[test]
fn a_directory_this_user_cannot_write_is_refused_before_the_download() {
    let w = World::new();
    w.publish_good();
    let dir = w.exe.parent().unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
    // root ignores the mode, so there is nothing to refuse.
    if fs::write(dir.join("probe"), b"").is_ok() {
        return;
    }
    let (code, out, err) = w.update();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(code, 2, "{out}\n{err}");
    assert!(err.contains("cannot write to"), "{err}");
    assert!(!out.contains("Downloading"), "{out}");
    w.assert_untouched();
}

// ── automatic updates: the same release, installed by a running daemon ───────────────────────

/// A buyer daemon run from the installed binary of a [`World`], looking for a release every second.
struct Daemon<'a> {
    world: &'a World,
    /// Short, unlike `world`'s directory: the daemon's socket path has a length limit.
    home: tempfile::TempDir,
    child: Option<Child>,
}

impl<'a> Daemon<'a> {
    /// Bootstraps a home whose config.toml gets `config` on top, without starting anything.
    fn home(world: &'a World, config: &str) -> Self {
        let daemon = Self {
            world,
            home: tempfile::Builder::new().prefix("mpau").tempdir().unwrap(),
            child: None,
        };
        let (code, out) = daemon.run(&["trade", "recover"]);
        assert_eq!(code, 0, "{out}");
        let path = daemon.home.path().join("config.toml");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{config}\n{text}")).unwrap();
        daemon
    }

    fn command(&self, exe: &Path) -> Command {
        let mut cmd = Command::new(exe);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("MAXPLAYER_") {
                cmd.env_remove(key);
            }
        }
        let file = |name: &str| format!("file://{}", self.world.path(name).display());
        cmd.env("MAXPLAYER_RELEASES_LATEST_URL", file("latest.json"))
            .env("MAXPLAYER_AUTO_UPDATE_FROM", file("release"))
            .env("MAXPLAYER_AUTO_UPDATE_POLL_SECS", "1")
            .env("MAXPLAYER_RELAY_URL", "ws://127.0.0.1:9")
            .env("MAXPLAYER_HOME", self.home.path())
            .env("HOME", self.world.tmp.path())
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null());
        cmd
    }

    /// `maxplayer <args>` of the version under test on this home: exit code, stdout and stderr.
    fn run(&self, args: &[&str]) -> (i32, String) {
        let output = self
            .command(Path::new(env!("CARGO_BIN_EXE_maxplayer")))
            .args(args)
            .output()
            .unwrap();
        let text = [output.stdout, output.stderr].concat();
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8(text).unwrap(),
        )
    }

    fn serve(mut self) -> Self {
        let log = fs::File::create(self.home.path().join("log")).unwrap();
        let child = self
            .command(&self.world.exe)
            .args(["buyer", "serve"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        self.child = Some(child);
        self
    }

    fn log(&self) -> String {
        fs::read_to_string(self.home.path().join("log")).unwrap()
    }

    fn wait_for(&mut self, text: &str) {
        let start = Instant::now();
        while !self.log().contains(text) {
            let exited = self.child.as_mut().unwrap().try_wait().unwrap();
            assert!(
                exited.is_none(),
                "daemon exited: {exited:?}\n{}",
                self.log()
            );
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "never logged {text:?}:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Off by default; turned on and off again under a running daemon, which keeps running throughout.
#[test]
fn a_daemon_installs_a_release_only_while_it_is_turned_on() {
    let w = World::new();
    w.publish_good();
    let mut daemon = Daemon::home(&w, "").serve();
    std::thread::sleep(Duration::from_secs(4));
    assert!(!daemon.log().contains("auto update"), "{}", daemon.log());
    w.assert_untouched();
    let (_, out) = daemon.run(&["update", "auto"]);
    assert_eq!(out.trim(), "automatic updates: off");

    let (code, out) = daemon.run(&["update", "auto", "on"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("automatic updates: on"), "{out}");
    daemon.wait_for(&format!("installed maxplayer {NEW} at "));
    let (_, version, _) = w.run(&w.exe, &["--version"]);
    assert_eq!(version.trim(), format!("maxplayer {NEW} ({COMMIT})"));
    w.assert_no_leftovers();
    assert!(
        daemon
            .log()
            .contains(&format!("This daemon keeps running {VERSION} until"))
    );

    // The next check looks at the installed file, not at the version that is still running: nothing
    // is downloaded again.
    fs::remove_dir_all(w.path("release")).unwrap();
    daemon.wait_for(&format!("maxplayer {NEW} is installed. This daemon keeps"));
    let (_, out) = daemon.run(&["update", "auto"]);
    assert!(out.contains("last check (0 min ago)"), "{out}");
    assert!(
        out.contains(&format!("maxplayer {NEW} is installed")),
        "{out}"
    );

    let (code, out) = daemon.run(&["update", "auto", "off"]);
    assert_eq!(code, 0, "{out}");
    std::thread::sleep(Duration::from_secs(2));
    let before = daemon.log();
    w.latest("v999.0.1");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(daemon.log(), before, "checked while off");
}

/// Each is refused by the updater itself, without a doctor in front of it.
#[test]
fn a_daemon_leaves_its_binary_alone_when_it_must() {
    let release = format!("maxplayer {NEW} ({COMMIT})");
    let bad = "a".repeat(64);
    let image = "[sandbox]\nmode = \"docker\"\nimage = \"my/image:1\"\n";
    for (tag, digest, sandbox, logged) in [
        (NEW, Some(bad.as_str()), "", "does not match the release"),
        ("999.0.0-rc1", None, "", "is a pre-release; nothing"),
        ("0.0.1", None, "", "is up to date (latest release: 0.0.1)"),
        (
            NEW,
            None,
            image,
            "refused: [sandbox] image = \"my/image:1\"",
        ),
    ] {
        let w = World::new();
        w.publish(&release, digest);
        w.latest(&format!("v{tag}"));
        let mut daemon = Daemon::home(&w, "auto_update = true");
        let config = daemon.home.path().join("config.toml");
        let text = fs::read_to_string(&config).unwrap();
        fs::write(&config, format!("{text}\n{sandbox}")).unwrap();
        daemon = daemon.serve();
        daemon.wait_for(logged);
        std::thread::sleep(Duration::from_millis(1500));
        w.assert_untouched();
        assert_eq!(daemon.log().matches(logged).count(), 1, "logged once");
    }
}

/// The setting counts when the file is replaced, not only when the check starts. The daemon waits in
/// the download, because its SHA256SUMS is a pipe, while the config changes.
#[test]
fn a_config_change_during_the_download_is_respected() {
    let image = "auto_update = true\n[sandbox]\nmode = \"docker\"\nimage = \"my/image:1\"\n";
    for (config, logged) in [
        ("", "not installed: automatic updates were turned off"),
        (image, "not installed: [sandbox] image = \"my/image:1\""),
    ] {
        let w = World::new();
        w.publish_good();
        let sums = w.path("release/SHA256SUMS");
        let text = fs::read(&sums).unwrap();
        fs::remove_file(&sums).unwrap();
        let made = Command::new("mkfifo").arg(&sums).status().unwrap();
        assert!(made.success());
        let mut daemon = Daemon::home(&w, "auto_update = true").serve();
        // Opening the pipe for writing returns once the daemon has opened it for reading.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(fs::OpenOptions::new().write(true).open(sums)));
        let mut pipe = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the daemon reads SHA256SUMS")
            .unwrap();
        fs::write(daemon.home.path().join("config.toml"), config).unwrap();
        std::io::Write::write_all(&mut pipe, &text).unwrap();
        drop(pipe);
        daemon.wait_for(logged);
        w.assert_untouched();
    }
}

#[test]
fn an_npm_install_is_only_told_about_a_release_by_its_daemon() {
    let w = World::installed_at("lib/node_modules/@maxplayer/cli/bin");
    w.publish_good();
    let mut daemon = Daemon::home(&w, "auto_update = true").serve();
    daemon.wait_for("npm install -g maxplayer@latest");
    w.assert_untouched();
}

/// `doctor` fails, which is what stops `seller serve`, and the command does not set it.
#[test]
fn a_custom_sandbox_image_and_automatic_updates_exclude_each_other() {
    let w = World::new();
    let daemon = Daemon::home(&w, "");
    let config = daemon.home.path().join("config.toml");
    let text = fs::read_to_string(&config).unwrap();
    let image = "[sandbox]\nmode = \"docker\"\nimage = \"my/image:1\"\n";
    fs::write(&config, format!("{text}\n{image}")).unwrap();
    let row = || {
        let (_, out) = daemon.run(&["doctor", "--offline"]);
        let mut rows = out.lines().filter(|line| line.contains(" auto update — "));
        let row = rows.next().expect("an auto update row").to_owned();
        assert_eq!(rows.next(), None, "one row");
        row
    };
    assert!(row().starts_with("PASS"), "{}", row());

    let (code, out) = daemon.run(&["update", "auto", "on"]);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("were not turned on"), "{out}");
    assert!(!fs::read_to_string(&config).unwrap().contains("auto_update"));

    fs::write(&config, format!("auto_update = true\n{text}\n{image}")).unwrap();
    assert!(row().starts_with("FAIL"), "{}", row());
    fs::write(&config, format!("auto_update = true\n{text}")).unwrap();
    assert!(row().starts_with("PASS"), "{}", row());
}
