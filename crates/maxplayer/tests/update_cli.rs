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

    /// What the list of releases answers.
    fn releases(&self, tags: &[&str]) {
        let list: Vec<_> = tags
            .iter()
            .map(|tag| serde_json::json!({ "tag_name": tag }))
            .collect();
        fs::write(
            self.path("latest.json"),
            serde_json::to_string(&list).unwrap(),
        )
        .unwrap();
    }

    /// Publish a release whose `maxplayer` reports `line`, listed in SHA256SUMS with `digest` (the
    /// real one when `None`).
    fn publish(&self, line: &str, digest: Option<&str>) {
        self.publish_version(NEW, line, digest);
    }

    fn publish_version(&self, version: &str, line: &str, digest: Option<&str>) {
        let script = format!("#!/bin/sh\n[ \"$1\" = --version ] && echo '{line}'\n");
        let stem = format!("maxplayer-{version}-{}", platform());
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

    /// A good release whose SHA256SUMS is a pipe: whoever installs it waits there.
    fn publish_paused(&self) -> Paused {
        self.publish_good();
        self.pause()
    }

    /// Turns the SHA256SUMS of the published release into a pipe.
    fn pause(&self) -> Paused {
        let sums = self.path("release/SHA256SUMS");
        let text = fs::read(&sums).unwrap();
        fs::remove_file(&sums).unwrap();
        let made = Command::new("mkfifo").arg(&sums).status().unwrap();
        assert!(made.success());
        Paused { sums, text }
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

struct Paused {
    sums: PathBuf,
    text: Vec<u8>,
}

impl Paused {
    /// Waits until the updater reads SHA256SUMS. It goes on when the text is written to the pipe.
    fn reached(&self) -> (fs::File, Vec<u8>) {
        // Opening the pipe for writing returns once the other side has opened it for reading.
        let (tx, rx) = std::sync::mpsc::channel();
        let sums = self.sums.clone();
        std::thread::spawn(move || tx.send(fs::OpenOptions::new().write(true).open(sums)));
        let pipe = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the updater reads SHA256SUMS");
        (pipe.unwrap(), self.text.clone())
    }
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "never: {what}");
        std::thread::sleep(Duration::from_millis(50));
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

/// The directory of the binary in a global npm install; the prefix is the world's directory.
fn global_npm_dir() -> String {
    format!(
        "lib/node_modules/maxplayer/node_modules/@maxplayerai/{}/bin",
        platform()
    )
}

/// A global npm install, and an `npm` in the same prefix that installs a package whose binary is the
/// new release. `fail` is the npm command (`cache` or `install`) that fails instead.
fn npm_world(fail: &str) -> World {
    let w = World::installed_at(&global_npm_dir());
    fs::write(w.path("lib/node_modules/maxplayer/old-file"), "").unwrap();
    fs::create_dir(w.path("bin")).unwrap();
    // Like npm, it removes the old package and does not write into its files.
    let npm = format!(
        "#!/bin/sh\necho \"$@\" >> '{log}'\n\
         [ \"$1\" = '{fail}' ] && echo 'npm error code ETARGET' >&2 && exit 1\n\
         [ \"$1\" = install ] || exit 0\n\
         rm -r '{package}'\n\
         mkdir -p '{dir}'\n\
         printf '#!/bin/sh\\necho \"maxplayer {NEW} ({COMMIT})\"\\n' > '{dir}/maxplayer'\n\
         chmod 755 '{dir}/maxplayer'\n",
        log = w.path("npm-args").display(),
        package = w.path("lib/node_modules/maxplayer").display(),
        dir = w.path(&global_npm_dir()).display(),
    );
    test_exec::write_from_child(&w.path("bin/npm"), npm);
    fs::set_permissions(w.path("bin/npm"), fs::Permissions::from_mode(0o755)).unwrap();
    w
}

#[test]
fn a_global_npm_install_is_updated_by_npm_to_the_release() {
    let w = npm_world("");
    let (code, out, err) = w.run(&w.exe, &["update"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(
        out.contains(&format!("from maxplayer {VERSION} to maxplayer {NEW}."))
            && out.contains("Nothing was restarted"),
        "{out}"
    );
    let (_, version, _) = w.run(&w.exe, &["--version"]);
    assert_eq!(version.trim(), format!("maxplayer {NEW} ({COMMIT})"));
    // Everything is downloaded before npm touches the install.
    let args = fs::read_to_string(w.path("npm-args")).unwrap();
    let prefix = format!(" --prefix {} ", w.tmp.path().display());
    let (cache, install) = args.trim_end().split_once('\n').unwrap();
    assert!(
        cache.starts_with(&format!(
            "cache add maxplayer@{NEW} @maxplayerai/{}@{NEW}{prefix}",
            platform()
        )),
        "{args}"
    );
    assert!(
        install.starts_with(&format!(
            "install --global --include=optional maxplayer@{NEW}{prefix}"
        )),
        "{args}"
    );
}

#[test]
fn a_failed_npm_update_keeps_the_install_and_says_why() {
    for fail in ["cache", "install"] {
        let w = npm_world(fail);
        let (code, out, err) = w.run(&w.exe, &["update"]);
        assert_eq!(code, 2, "{fail}: {out}\n{err}");
        assert!(
            err.contains("code ETARGET")
                && err.contains("The installed version was kept.")
                && err.contains(&format!(
                    "npm install -g --prefix {}",
                    w.tmp.path().display()
                )),
            "{fail}: {err}"
        );
        let args = fs::read_to_string(w.path("npm-args")).unwrap();
        assert!(args.lines().last().unwrap().starts_with(fail), "{args}");
        assert!(w.path("lib/node_modules/maxplayer/old-file").exists());
        w.assert_untouched();
    }
}

#[test]
fn a_global_npm_install_without_npm_says_so() {
    let w = World::installed_at(&global_npm_dir());
    fs::create_dir(w.path("bin")).unwrap();
    // No npm in the prefix, and none on this PATH.
    let output = Command::new(&w.exe)
        .arg("update")
        .env(
            "MAXPLAYER_RELEASES_LATEST_URL",
            format!("file://{}", w.path("latest.json").display()),
        )
        .env("MAXPLAYER_HOME", w.path("home"))
        .env("PATH", w.path("release"))
        .output()
        .unwrap();
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(err.contains("could not run npm"), "{err}");
    w.assert_untouched();
}

#[test]
fn an_npm_install_in_a_project_is_not_changed() {
    let w = World::installed_at(&format!("app/node_modules/@maxplayerai/{}/bin", platform()));
    let (code, out, err) = w.run(&w.exe, &["update"]);
    assert_eq!(code, 2, "{out}\n{err}");
    assert!(
        err.contains(&format!("the project in {}", w.path("app").display()))
            && err.contains("npm install maxplayer@latest"),
        "{err}"
    );
    w.assert_untouched();
    let (code, _, err) = w.update();
    assert_eq!(code, 2);
    assert!(err.contains("--from is not for an npm install"), "{err}");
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

/// A daemon run from the installed binary of a [`World`], looking for a release every second.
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

    /// `maxplayer <args>` of the installed binary, with the real periods between checks.
    fn agent(&self, args: &[&str]) -> Command {
        let mut cmd = self.command(&self.world.exe);
        cmd.env_remove("MAXPLAYER_AUTO_UPDATE_POLL_SECS").args(args);
        cmd
    }

    /// The background checks of the installed binary that run now.
    fn background_pids(&self) -> Vec<String> {
        let pattern = format!("{} __auto-update", self.world.exe.display());
        let found = Command::new("pgrep").args(["-f", &pattern]).output();
        let pids = String::from_utf8(found.expect("run pgrep").stdout).unwrap();
        pids.lines().map(str::to_owned).collect()
    }

    fn state(&self) -> Option<serde_json::Value> {
        let state = fs::read(self.home.path().join("auto-update.json")).ok()?;
        Some(serde_json::from_slice(&state).unwrap())
    }

    fn serve(self) -> Self {
        self.start(&["buyer", "serve"])
    }

    fn start(mut self, args: &[&str]) -> Self {
        let log = fs::File::create(self.home.path().join("log")).unwrap();
        let child = self
            .command(&self.world.exe)
            .args(args)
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

const RC: &str = "999.0.0-rc2";

fn publish_rc(w: &World) {
    w.publish_version(RC, &format!("maxplayer {RC} ({COMMIT})"), None);
    w.releases(&["v999.0.0-rc1", &format!("v{RC}"), "v0.0.1"]);
}

/// `on --rc` installs a candidate and then the stable release of the same version; `on` and `off`
/// take the candidates away again.
#[test]
fn release_candidates_are_installed_only_with_rc() {
    let w = World::new();
    publish_rc(&w);
    let mut daemon = Daemon::home(&w, "").serve();
    let config = || fs::read_to_string(daemon.home.path().join("config.toml")).unwrap();
    let (code, out) = daemon.run(&["update", "auto", "on", "--rc"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("automatic updates: on, with release candidates")
            && out.contains("Newer stable releases and release candidates are installed"),
        "{out}"
    );
    assert!(config().contains("auto_update_rc = true"), "{}", config());
    let (_, out) = daemon.run(&["doctor", "--offline"]);
    assert!(
        out.contains("on (newer stable releases and release candidates are"),
        "{out}"
    );
    daemon.wait_for(&format!("installed maxplayer {RC} at "));

    // The stand-in reports its version like a release, so the next check compares with the candidate.
    w.publish_good();
    w.releases(&[&format!("v{RC}"), &format!("v{NEW}")]);
    daemon.wait_for(&format!("installed maxplayer {NEW} at "));
    assert!(daemon.log().contains(&format!("(it was {RC})")));

    let (_, out) = daemon.run(&["update", "auto", "on"]);
    assert!(out.starts_with("automatic updates: on\n"), "{out}");
    let path = daemon.home.path().join("config.toml");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("auto_update = true") && !text.contains("auto_update_rc"));
    daemon.run(&["update", "auto", "on", "--rc"]);
    daemon.run(&["update", "auto", "off"]);
    assert!(!fs::read_to_string(&path).unwrap().contains("auto_update"));
}

/// The background check of a home without a daemon follows the same setting.
#[test]
fn a_background_check_installs_a_release_candidate_only_with_rc() {
    for (config, installed) in [
        ("auto_update = true\nauto_update_rc = true", true),
        ("auto_update = true", false),
        ("auto_update_rc = true", false),
    ] {
        let w = World::new();
        publish_rc(&w);
        let agent = Daemon::home(&w, config);
        agent.agent(&["team", "inbox"]).output().unwrap();
        if config.starts_with("auto_update =") {
            wait_until("the check finishes", || {
                agent.state().is_some_and(|s| s["checked_at"].is_u64())
            });
        } else {
            assert_eq!(agent.state(), None, "a check started while off");
        }
        let (_, version, _) = w.run(&w.exe, &["--version"]);
        assert_eq!(version.contains(RC), installed, "{config}: {version}");
    }
}

/// Going back to stable releases counts for a candidate that is being downloaded.
#[test]
fn a_release_candidate_is_not_installed_when_rc_was_turned_off_during_the_download() {
    let w = World::new();
    publish_rc(&w);
    let download = w.pause();
    let mut daemon = Daemon::home(&w, "auto_update = true\nauto_update_rc = true").serve();
    let (mut pipe, text) = download.reached();
    let (code, out) = daemon.run(&["update", "auto", "on"]);
    assert_eq!(code, 0, "{out}");
    std::io::Write::write_all(&mut pipe, &text).unwrap();
    drop(pipe);
    daemon.wait_for("not installed: release candidates were turned off");
    w.assert_untouched();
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
        let download = w.publish_paused();
        let mut daemon = Daemon::home(&w, "auto_update = true").serve();
        let (mut pipe, text) = download.reached();
        fs::write(daemon.home.path().join("config.toml"), config).unwrap();
        std::io::Write::write_all(&mut pipe, &text).unwrap();
        drop(pipe);
        daemon.wait_for(logged);
        w.assert_untouched();
    }
}

#[test]
fn a_daemon_updates_a_global_npm_install_and_only_tells_a_project_one() {
    let w = npm_world("");
    let mut daemon = Daemon::home(&w, "auto_update = true").serve();
    daemon.wait_for(&format!("installed maxplayer {NEW} at "));
    let (_, version, _) = w.run(&w.exe, &["--version"]);
    assert_eq!(version.trim(), format!("maxplayer {NEW} ({COMMIT})"));

    let w = World::installed_at(&format!("app/node_modules/@maxplayerai/{}/bin", platform()));
    let mut daemon = Daemon::home(&w, "auto_update = true").serve();
    daemon.wait_for("npm install maxplayer@latest");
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

/// The same for an install that does not update itself: the setting never says "on" there for nothing.
#[test]
fn automatic_updates_are_refused_on_an_install_that_cannot_have_them() {
    let w = World::installed_at(&format!("app/node_modules/@maxplayerai/{}/bin", platform()));
    let home = Daemon::home(&w, "");
    let config = home.home.path().join("config.toml");
    let text = fs::read_to_string(&config).unwrap();
    let run = |args: &[&str]| {
        let output = home.agent(args).output().unwrap();
        let text = [output.stdout, output.stderr].concat();
        (output.status.code(), String::from_utf8(text).unwrap())
    };
    let how = format!("the project in {}", w.path("app").display());

    let (code, out) = run(&["update", "auto", "on"]);
    assert_eq!(code, Some(2), "{out}");
    assert!(
        out.contains("were not turned on") && out.contains(&how),
        "{out}"
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), text);

    fs::write(&config, format!("auto_update = true\n{text}")).unwrap();
    let (_, out) = run(&["update", "auto"]);
    assert!(
        out.contains("They cannot work here") && out.contains(&how),
        "{out}"
    );
    let (_, out) = run(&["doctor", "--offline"]);
    let row = out.lines().find(|line| line.contains(" auto update — "));
    let row = row.expect("an auto update row");
    assert!(row.starts_with("FAIL") && row.contains(&how), "{row}");
}

/// `team watch` is a daemon like the buyer and the seller, and doctor names it when it is outdated.
#[test]
fn a_team_watch_installs_a_release_and_doctor_asks_for_its_restart() {
    let w = World::new();
    w.publish_good();
    let mut watch = Daemon::home(&w, "").start(&["team", "watch"]);
    watch.wait_for("maxplayer team watch: ");
    std::thread::sleep(Duration::from_secs(3));
    assert!(!watch.log().contains("auto update"), "{}", watch.log());
    w.assert_untouched();

    let (code, out) = watch.run(&["update", "auto", "on"]);
    assert_eq!(code, 0, "{out}");
    watch.wait_for(&format!("installed maxplayer {NEW} at "));
    let (_, version, _) = w.run(&w.exe, &["--version"]);
    assert_eq!(version.trim(), format!("maxplayer {NEW} ({COMMIT})"));
    if cfg!(target_os = "linux") {
        let (_, out) = watch.run(&["doctor", "--offline"]);
        let pid = watch.child.as_ref().unwrap().id();
        let row = format!("team watch daemon pid {pid} runs a binary that has since been replaced");
        assert!(out.contains(&row), "{out}");
        assert!(out.contains("restart `maxplayer team watch`"), "{out}");
    }
}

/// The check runs in one process of its own, however many commands ask for it. The commands return
/// while its download is still waiting (`output` also waits for every holder of their stdout).
#[test]
fn team_commands_start_one_background_check_and_do_not_wait_for_it() {
    let w = World::new();
    let download = w.publish_paused();
    let agent = Daemon::home(&w, "auto_update = true");
    let commands: Vec<_> = [["team", "inbox"], ["team", "inbox"], ["team", "inbox"]]
        .iter()
        .map(|args| {
            let mut cmd = agent.agent(args);
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            cmd.spawn().unwrap()
        })
        .collect();
    for command in commands {
        let output = command.wait_with_output().unwrap();
        let text = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
        assert!(!text.contains("update"), "silent: {text}");
    }
    let (mut pipe, text) = download.reached();
    agent.agent(&["team", "inbox"]).output().unwrap();
    assert_eq!(agent.background_pids().len(), 1);
    w.assert_untouched();
    let (_, out) = agent.run(&["update", "auto"]);
    assert!(out.contains("min ago has not finished"), "{out}");
    assert!(!out.contains("last check"), "{out}");

    std::io::Write::write_all(&mut pipe, &text).unwrap();
    drop(pipe);
    wait_until("the check finishes", || {
        agent.state().is_some_and(|s| s["checked_at"].is_u64())
    });
    let (_, version, _) = w.run(&w.exe, &["--version"]);
    assert_eq!(version.trim(), format!("maxplayer {NEW} ({COMMIT})"));
    w.assert_no_leftovers();
    let (_, out) = agent.run(&["update", "auto"]);
    assert!(
        out.contains(&format!("installed maxplayer {NEW} at ")),
        "{out}"
    );
    assert!(out.contains("The next maxplayer command runs it"), "{out}");
    assert!(!out.contains("has not finished"), "{out}");
}

/// A sandbox may end every process of a command. Nothing is broken, and a later command tries again.
#[test]
fn a_background_check_that_was_stopped_is_started_again_later() {
    let w = World::new();
    let download = w.publish_paused();
    let agent = Daemon::home(&w, "auto_update = true");
    agent.agent(&["team", "inbox"]).output().unwrap();
    let (pipe, text) = download.reached();
    let pids = agent.background_pids();
    let killed = Command::new("kill").arg("-9").args(&pids).status().unwrap();
    assert!(killed.success());
    wait_until("the check is gone", || agent.background_pids().is_empty());
    drop(pipe);
    let ino = |path: &Path| fs::metadata(path).unwrap().ino();
    assert_eq!(ino(&w.exe), ino(Path::new(env!("CARGO_BIN_EXE_maxplayer"))));

    let started = agent.state().unwrap();
    agent.agent(&["team", "inbox"]).output().unwrap();
    assert_eq!(agent.state().unwrap(), started, "tried again at once");

    fs::remove_file(&download.sums).unwrap();
    fs::write(&download.sums, text).unwrap();
    let earlier = started["started_at"].as_u64().unwrap() - 31 * 60;
    let state = format!("{{\"started_at\":{earlier}}}");
    fs::write(agent.home.path().join("auto-update.json"), state).unwrap();
    // `send` this time: it does the same.
    agent
        .agent(&["team", "send", "crew", "hi"])
        .output()
        .unwrap();
    wait_until("the release is installed", || {
        w.run(&w.exe, &["--version"]).1.contains(NEW)
    });
}

/// The state file is written before a process is started, so without it none was.
#[test]
fn no_background_check_starts_when_none_is_wanted_or_due() {
    let w = World::new();
    w.publish_good();
    let image = "\n[sandbox]\nmode = \"docker\"\nimage = \"my/image:1\"\n";
    for (config, tail, args) in [
        ("", "", ["team", "inbox"]),
        ("auto_update = true", image, ["team", "inbox"]),
        ("auto_update = true", "", ["team", "list"]),
        ("auto_update = true", "", ["update", "auto"]),
    ] {
        let agent = Daemon::home(&w, config);
        let path = agent.home.path().join("config.toml");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{text}{tail}")).unwrap();
        agent.agent(&args).output().unwrap();
        assert_eq!(agent.state(), None, "{config}{tail} {args:?}");
    }

    // A daemon of this home, or an earlier command, checked an hour ago.
    let agent = Daemon::home(&w, "auto_update = true");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let state = serde_json::json!({"checked_at": now.unwrap().as_secs() - 3600, "result": "x"});
    let path = agent.home.path().join("auto-update.json");
    fs::write(path, state.to_string()).unwrap();
    agent.agent(&["team", "inbox"]).output().unwrap();
    assert_eq!(agent.state(), Some(state));
    w.assert_untouched();
}

/// An agent that only has the MCP server gets the same check, from a server that stays up.
#[test]
fn the_mcp_team_tools_start_the_background_check() {
    use std::io::{BufRead, Write};
    let w = World::new();
    w.publish_good();
    let agent = Daemon::home(&w, "auto_update = true");
    let mut server = agent
        .agent(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = server.stdin.take().unwrap();
    let mut replies = std::io::BufReader::new(server.stdout.take().unwrap()).lines();
    let mut call = |id: u32, tool: &str| {
        let params = serde_json::json!({"name": tool, "arguments": {}});
        let request = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params});
        writeln!(stdin, "{request}").unwrap();
        replies.next().unwrap().unwrap()
    };
    call(1, "team_list");
    assert_eq!(agent.state(), None, "team_list started a check");
    call(2, "team_inbox");
    wait_until("the release is installed", || {
        w.run(&w.exe, &["--version"]).1.contains(NEW)
    });
    let children = || {
        let pid = server.id().to_string();
        let found = Command::new("pgrep").args(["-P", &pid]).output();
        found.expect("run pgrep").stdout
    };
    wait_until("the server reaps the check", || children().is_empty());
    assert_eq!(server.try_wait().unwrap(), None, "the server stays up");
    server.kill().unwrap();
    server.wait().unwrap();
}
